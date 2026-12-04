import SwiftUI
import UniformTypeIdentifiers

/// APK management: import an APK/XAPK/APKS, inspect it with the Rust core's
/// ZIP/manifest parser, and see whether it is installable into the guest.
struct AppsView: View {
    @EnvironmentObject var engine: RuntimeEngine
    @State private var showPicker = false
    @State private var inspected: APKInfo?
    @State private var errorText: String?
    @State private var staged: [String] = []

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(spacing: GraftTheme.Metrics.stackSpacing) {
                    importCard
                    if let info = inspected {
                        inspectCard(info)
                    }
                    if let errorText {
                        errorCard(errorText)
                    }
                    stagedCard
                    noteCard
                }
                .padding(.horizontal, 16)
                .padding(.top, 8)
                .padding(.bottom, 28)
            }
            .background(Color(.systemGroupedBackground))
            .navigationTitle("应用")
            .navigationBarTitleDisplayMode(.inline)
            .fileImporter(
                isPresented: $showPicker,
                allowedContentTypes: Self.apkTypes,
                allowsMultipleSelection: false
            ) { result in
                handle(result)
            }
        }
    }

    private static var apkTypes: [UTType] {
        var types: [UTType] = [.zip, .data]
        for ext in ["apk", "xapk", "apks", "apkm"] {
            if let t = UTType(filenameExtension: ext) { types.append(t) }
        }
        return types
    }

    // MARK: - Import

    private var importCard: some View {
        GraftCard(title: "安装应用", systemImage: "square.and.arrow.down") {
            Button {
                showPicker = true
            } label: {
                HStack(spacing: 12) {
                    Image(systemName: "plus.circle.fill")
                        .font(.system(size: 22))
                        .foregroundStyle(GraftTheme.accent)
                    VStack(alignment: .leading, spacing: 2) {
                        Text("选择 APK 文件")
                            .font(.system(size: 15, weight: .semibold))
                            .foregroundStyle(.primary)
                        Text("支持 .apk / .xapk / .apks / .apkm")
                            .font(.system(size: 12))
                            .foregroundStyle(.secondary)
                    }
                    Spacer(minLength: 0)
                    Image(systemName: "chevron.right")
                        .font(.system(size: 12, weight: .semibold))
                        .foregroundStyle(.tertiary)
                }
                .padding(14)
                .background(
                    RoundedRectangle(cornerRadius: 14, style: .continuous)
                        .fill(GraftTheme.accentSoft)
                )
            }
            .buttonStyle(.plain)

            Text("也可以在「文件」App 里直接点开 APK，Graft 会作为处理者打开。")
                .font(.system(size: 12))
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    // MARK: - Inspect result

    private func inspectCard(_ info: APKInfo) -> some View {
        GraftCard(title: "解析结果", systemImage: "doc.text.magnifyingglass") {
            VStack(spacing: 10) {
                KeyValueRow(key: "文件名", value: info.fileName, mono: true)
                Divider()
                KeyValueRow(key: "大小",
                            value: ByteCountFormatter.string(fromByteCount: info.size,
                                                              countStyle: .file))
                Divider()
                KeyValueRow(key: "DEX 数量", value: "\(info.dexCount)")
                Divider()
                KeyValueRow(key: "arm64-v8a 原生库",
                            value: info.hasArm64Native ? "有（\(info.nativeLibs.count) 个）" : "无",
                            valueKind: info.hasArm64Native ? .ok : .pending)
            }

            if !info.nativeLibs.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text("原生库")
                        .font(.system(size: 12, weight: .semibold))
                        .foregroundStyle(.secondary)
                    ForEach(info.nativeLibs.prefix(8), id: \.self) { lib in
                        Text(lib)
                            .font(GraftTheme.Type_.monoSmall)
                            .foregroundStyle(.secondary)
                    }
                    if info.nativeLibs.count > 8 {
                        Text("… 另有 \(info.nativeLibs.count - 8) 个")
                            .font(GraftTheme.Type_.monoSmall)
                            .foregroundStyle(.tertiary)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.top, 4)
            }
        }
    }

    private func errorCard(_ text: String) -> some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: "xmark.octagon.fill")
                .foregroundStyle(GraftTheme.danger)
            Text(text)
                .font(.system(size: 13))
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 0)
        }
        .padding(14)
        .background(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .fill(GraftTheme.danger.opacity(0.09))
        )
    }

    // MARK: - Staged

    private var stagedCard: some View {
        GraftCard(title: "已暂存到客体", systemImage: "tray.full") {
            if staged.isEmpty {
                Text("暂无。导入的 APK 会暂存到 Documents/guest/data/app。")
                    .font(.system(size: 13))
                    .foregroundStyle(.secondary)
            } else {
                VStack(spacing: 6) {
                    ForEach(staged, id: \.self) { name in
                        HStack(spacing: 8) {
                            Image(systemName: "shippingbox")
                                .font(.system(size: 12))
                                .foregroundStyle(GraftTheme.accent)
                            Text(name)
                                .font(GraftTheme.Type_.monoSmall)
                            Spacer(minLength: 0)
                        }
                    }
                }
            }
        }
    }

    private var noteCard: some View {
        GraftCard(title: "说明", systemImage: "info.circle") {
            Text("APK 解析由自研 core 的 ZIP 中央目录 + AndroidManifest 检查完成。真正的安装（PackageManager / Binder）需要客体 Android 用户态运行后才可用，目前客体尚未进入桌面，因此这里只做解析与暂存。")
                .font(.system(size: 12))
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    // MARK: - Handling

    private func handle(_ result: Result<[URL], Error>) {
        errorText = nil
        inspected = nil
        switch result {
        case .failure(let error):
            errorText = "无法打开文件：\(error.localizedDescription)"
        case .success(let urls):
            guard let url = urls.first else { return }
            let needsScope = url.startAccessingSecurityScopedResource()
            defer { if needsScope { url.stopAccessingSecurityScopedResource() } }
            do {
                let info = try APKInstaller.inspect(url: url)
                inspected = info
                if APKInstaller.install(url: url, info: info) {
                    staged.insert(info.fileName, at: 0)
                    engine.appendLog("APK 已暂存：\(info.fileName)")
                } else {
                    errorText = "该 APK 不含 arm64-v8a 原生库，无法在 Graft 中运行"
                }
            } catch {
                errorText = error.localizedDescription
            }
        }
    }
}
