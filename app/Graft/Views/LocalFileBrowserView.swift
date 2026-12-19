import SwiftUI
import Foundation

/// An in-app file browser that reads the REAL filesystem directly.
///
/// Why this exists: on TrollStore (unsandboxed) installs, the system
/// `.fileImporter` / UIDocumentPicker is unreliable — the picker can present
/// and show the file, yet tapping it produces no completion callback (the
/// "能点但疯狂点没反应" symptom). Since a TrollStore app is unsandboxed, we
/// can simply enumerate the filesystem ourselves and copy the chosen image
/// straight from its real path — no security scope, no document picker.
///
/// This is presented as a sheet from the setup/onboarding "import image"
/// buttons, as a fallback that does not depend on UIDocumentPicker at all.
struct LocalFileBrowserView: View {
    @EnvironmentObject var importer: ImageImportController
    @Environment(\.dismiss) private var dismiss

    /// Directory currently shown.
    @State private var currentDir: String
    @State private var entries: [FileEntry] = []
    @State private var pathInput: String = ""
    @State private var showAllFiles = false
    @State private var status: String = ""
    @State private var imported = false

    init(initialDir: String? = nil) {
        _currentDir = State(initialValue: initialDir ?? Self.defaultDir)
    }

    private static let home = NSHomeDirectory()

    /// Prefer the directory where Safari/Filza usually drop a downloaded GSI.
    private static var defaultDir: String {
        let fm = FileManager.default
        let candidates = [
            "/var/mobile/Downloads",
            "/private/var/mobile/Downloads",
            "\(home)/Documents",
            "/var/mobile/Documents",
            "/var/tmp",
            "/"
        ]
        for c in candidates where fm.fileExists(atPath: c) { return c }
        return home
    }

    private static var quickPaths: [(String, String)] {
        [
            ("下载", "/var/mobile/Downloads"),
            ("文稿", "/var/mobile/Documents"),
            ("App 文稿", "\(home)/Documents"),
            ("媒体", "/var/mobile/Media"),
            ("临时", "/var/tmp"),
            ("根目录", "/")
        ]
    }

    struct FileEntry: Identifiable {
        let name: String
        let path: String
        let isDir: Bool
        let size: Int64
        var id: String { path }
    }

    /// Extensions that are plausible Android images / archives.
    private static let imageExts: Set<String> = [
        "img", "erofs", "bin", "raw", "xz", "gz", "tgz", "zip", "7z", "tar"
    ]

    var body: some View {
        NavigationStack {
            VStack(spacing: 10) {
                pathBar
                quickPathsView
                if !status.isEmpty {
                    Text(status)
                        .font(.system(size: 12))
                        .foregroundStyle(status.hasPrefix("已导入") ? GraftTheme.accent : GraftTheme.danger)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                List {
                    ForEach(entries) { entry in
                        Button {
                            if entry.isDir {
                                currentDir = entry.path
                                pathInput = entry.path
                                load()
                            } else {
                                importFile(entry)
                            }
                        } label: {
                            HStack(spacing: 10) {
                                Image(systemName: entry.isDir ? "folder.fill" : "doc.fill")
                                    .foregroundStyle(entry.isDir ? GraftTheme.warn : GraftTheme.info)
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(entry.name)
                                        .font(.system(size: 14))
                                        .lineLimit(1)
                                    if !entry.isDir {
                                        Text(ByteCountFormatter.string(fromByteCount: entry.size, countStyle: .file))
                                            .font(GraftTheme.Type_.monoSmall)
                                            .foregroundStyle(.secondary)
                                    }
                                }
                                Spacer()
                                if !entry.isDir {
                                    Image(systemName: "arrow.down.circle")
                                        .foregroundStyle(GraftTheme.accent)
                                }
                            }
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                    }
                }
                .listStyle(.plain)

                Toggle("显示所有文件（默认只列镜像候选）", isOn: Binding(
                    get: { showAllFiles },
                    set: { showAllFiles = $0; load() }
                ))
                    .font(.system(size: 12))
                    .padding(.horizontal)
            }
            .navigationTitle("本机文件导入")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .navigationBarLeading) {
                    Button("关闭") { dismiss() }
                }
                ToolbarItem(placement: .navigationBarTrailing) {
                    Button {
                        currentDir = (currentDir as NSString).deletingLastPathComponent
                        if currentDir.isEmpty { currentDir = "/" }
                        pathInput = currentDir
                        load()
                    } label: {
                        Image(systemName: "arrow.up.folder")
                    }
                }
            }
            .onAppear { pathInput = currentDir; load() }
        }
    }

    private var pathBar: some View {
        HStack(spacing: 8) {
            TextField("目录路径", text: $pathInput)
                .font(GraftTheme.Type_.monoSmall)
                .textFieldStyle(.roundedBorder)
                .autocapitalization(.none)
                .disableAutocorrection(true)
            Button("前往") {
                currentDir = pathInput
                load()
            }
            .buttonStyle(.bordered)
        }
        .padding(.horizontal)
    }

    private var quickPathsView: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(Self.quickPaths, id: \.0) { label, path in
                    Button {
                        currentDir = path
                        pathInput = path
                        load()
                    } label: {
                        Text(label)
                            .font(.system(size: 12, weight: .semibold))
                            .padding(.horizontal, 10)
                            .padding(.vertical, 6)
                            .background(Capsule().fill(GraftTheme.accentSoft))
                            .foregroundStyle(GraftTheme.accent)
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(.horizontal)
        }
    }

    private func load() {
        status = ""
        let fm = FileManager.default
        guard fm.fileExists(atPath: currentDir) else {
            status = "目录不存在：\(currentDir)"
            entries = []
            return
        }
        do {
            let names = try fm.contentsOfDirectory(atPath: currentDir)
            var out: [FileEntry] = []
            for name in names {
                if name.hasPrefix(".") { continue }
                let full = (currentDir as NSString).appendingPathComponent(name)
                var isDir: ObjCBool = false
                guard fm.fileExists(atPath: full, isDirectory: &isDir) else { continue }
                let size: Int64 = isDir.boolValue ? 0 :
                    ((try? fm.attributesOfItem(atPath: full)[.size] as? NSNumber)?.int64Value ?? 0)
                if isDir.boolValue {
                    out.append(FileEntry(name: name, path: full, isDir: true, size: 0))
                } else {
                    let ext = (name as NSString).pathExtension.lowercased()
                    let isImage = Self.imageExts.contains(ext) || size > 50_000_000
                    if showAllFiles || isImage {
                        out.append(FileEntry(name: name, path: full, isDir: false, size: size))
                    }
                }
            }
            out.sort { a, b in
                if a.isDir != b.isDir { return a.isDir }
                if a.isDir { return a.name < b.name }
                return a.size > b.size
            }
            entries = out
            if out.isEmpty { status = "此目录没有镜像候选文件，可打开“显示所有文件”" }
        } catch {
            status = "读取失败：\(error.localizedDescription)"
            entries = []
        }
    }

    private func importFile(_ entry: FileEntry) {
        status = "正在导入 \(entry.name) …"
        importer.downloader.importLocal(URL(fileURLWithPath: entry.path))
        if let err = importer.downloader.errorMessage {
            status = "导入失败：\(err)"
        } else {
            status = "已导入 \(entry.name) · 回到“启动”页即可使用"
            imported = true
        }
    }
}
