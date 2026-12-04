import SwiftUI
import UniformTypeIdentifiers

/// Import Android packages, inspect them with the Rust core and stage them into
/// the guest's `/data/app`.
struct AppsView: View {
    @EnvironmentObject private var library: AppLibrary
    @EnvironmentObject private var root: RootManager

    @State private var isImporting = false
    @State private var pending: PendingAPK?
    @State private var errorMessage: String?

    var body: some View {
        NavigationStack {
            List {
                if let pending {
                    Section("待安装") {
                        PendingRow(pending: pending) {
                            install(pending)
                        } onCancel: {
                            self.pending = nil
                        }
                    }
                }

                Section {
                    if library.apps.isEmpty {
                        emptyState
                    } else {
                        ForEach(library.apps) { app in
                            InstalledRow(app: app,
                                         rootEnabled: root.enabled,
                                         granted: root.isGranted(app.displayName)) { granted in
                                root.setGrant(package: app.displayName, granted: granted)
                            }
                        }
                        .onDelete(perform: delete)
                    }
                } header: {
                    Text("已安装（\(library.apps.count)）")
                } footer: {
                    Text("包体暂存到客体 /data/app；安装到客体包管理器的流程随客体 init 一起落地。")
                }
            }
            .navigationTitle("应用")
            .toolbar {
                ToolbarItem(placement: .navigationBarTrailing) {
                    Button {
                        isImporting = true
                    } label: {
                        Label("导入 APK", systemImage: "plus")
                    }
                }
            }
            .fileImporter(isPresented: $isImporting,
                          allowedContentTypes: importTypes,
                          allowsMultipleSelection: false) { result in
                handleImport(result)
            }
            .alert("无法导入", isPresented: Binding(
                get: { errorMessage != nil },
                set: { if !$0 { errorMessage = nil } }
            )) {
                Button("好", role: .cancel) {}
            } message: {
                Text(errorMessage ?? "")
            }
        }
    }

    private var importTypes: [UTType] {
        var types: [UTType] = []
        for ext in ["apk", "xapk", "apks", "apkm"] {
            if let type = UTType(filenameExtension: ext) { types.append(type) }
        }
        types.append(.data)
        return types
    }

    private var emptyState: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("还没有应用")
                .font(.subheadline.weight(.medium))
            Text("点右上角导入 APK / XAPK / APKS，导入后会先检查清单、DEX 与 arm64 库。")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
        .padding(.vertical, 8)
    }

    private func handleImport(_ result: Result<[URL], Error>) {
        switch result {
        case .failure(let error):
            errorMessage = error.localizedDescription
        case .success(let urls):
            guard let url = urls.first else { return }
            guard let inspected = library.inspect(url: url) else {
                errorMessage = "无法读取 \(url.lastPathComponent)"
                return
            }
            pending = inspected
        }
    }

    private func install(_ pending: PendingAPK) {
        do {
            try library.install(pending)
            self.pending = nil
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    private func delete(at offsets: IndexSet) {
        for index in offsets {
            let app = library.apps[index]
            library.remove(app)
            root.setGrant(package: app.displayName, granted: false)
        }
    }
}

/// The imported package awaiting confirmation.
private struct PendingRow: View {
    let pending: PendingAPK
    let onInstall: () -> Void
    let onCancel: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            VStack(alignment: .leading, spacing: 2) {
                Text(pending.fileName)
                    .font(.subheadline.weight(.medium))
                Text(pending.report.package.isEmpty ? "包名未解析（清单已压缩）" : pending.report.package)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            HStack(spacing: 8) {
                CapabilityChip(title: "DEX \(pending.report.dexCount)", enabled: pending.report.dexCount > 0)
                CapabilityChip(title: "arm64 库 \(pending.report.arm64Libs.count)",
                               enabled: pending.report.hasArm64Native)
                CapabilityChip(title: pending.sizeDescription, enabled: true)
            }

            if let reason = pending.rejectionReason {
                Label(reason, systemImage: "xmark.circle.fill")
                    .font(.caption)
                    .foregroundStyle(GraftTheme.danger)
            }

            HStack(spacing: 10) {
                Button("安装到客体", action: onInstall)
                    .buttonStyle(.borderedProminent)
                    .tint(GraftTheme.accent)
                    .disabled(!pending.canInstall)
                Button("取消", role: .cancel, action: onCancel)
                    .buttonStyle(.bordered)
            }
        }
        .padding(.vertical, 4)
    }
}

/// One staged package, with the guest-root grant toggle.
private struct InstalledRow: View {
    let app: InstalledApp
    let rootEnabled: Bool
    let granted: Bool
    let onGrantChange: (Bool) -> Void

    var body: some View {
        HStack(spacing: 12) {
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .fill(GraftTheme.accent.opacity(0.16))
                .frame(width: 38, height: 38)
                .overlay(
                    Image(systemName: "app.badge")
                        .foregroundStyle(GraftTheme.accent)
                )
            VStack(alignment: .leading, spacing: 2) {
                Text(app.displayName)
                    .font(.subheadline.weight(.medium))
                    .lineLimit(1)
                Text("\(app.sizeDescription) · DEX \(app.dexCount) · arm64 \(app.arm64Libs.count)")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Spacer(minLength: 8)
            if rootEnabled {
                Toggle("root", isOn: Binding(get: { granted }, set: onGrantChange))
                    .labelsHidden()
            }
        }
        .padding(.vertical, 2)
    }
}
