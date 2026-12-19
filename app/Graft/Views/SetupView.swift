import SwiftUI
import UniformTypeIdentifiers

/// iDroid-style setup guide: check the device first, then install the guest
/// image. iDroid's `SetupActivity` walks the user through prerequisites and its
/// `FirmwareDownload` fetches the IPSW members before booting iOS. Graft mirrors
/// that flow for Android 17: verify the native-execution conditions on this
/// device, then install ANY Android guest image into Documents — by accelerated
/// download or by importing a local file.
struct SetupView: View {
    @EnvironmentObject var engine: RuntimeEngine
    @EnvironmentObject var importer: ImageImportController
    /// Shared with the root file picker so import progress/status shows up here.
    private var downloader: ImageDownloader { importer.downloader }
    @State private var urlText = ImageDownloader.defaultURL
    /// In-app filesystem browser — bypasses the system UIDocumentPicker, which
    /// can present but not deliver a selection on TrollStore installs.
    @State private var showLocalBrowser = false

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(spacing: 16) {
                    intro
                    conditionsCard
                    downloadCard
                    if let reason = downloader.errorMessage {
                        errorBanner(reason)
                    }
                }
                .padding(.horizontal, 16)
                .padding(.top, 8)
                .padding(.bottom, 28)
            }
            .background(Color(.systemGroupedBackground))
            .navigationTitle("安装系统")
            .navigationBarTitleDisplayMode(.inline)
            .onAppear { engine.prepare() }
            .sheet(isPresented: $showLocalBrowser) {
                LocalFileBrowserView()
                    .environmentObject(importer)
            }
        }
    }

    // MARK: - Intro

    private var intro: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("1 · 检查条件　2 · 下载镜像　3 · 启动")
                .font(.system(size: 15, weight: .semibold, design: .rounded))
            Text("与 iDroid 一样，Graft 先确认本机能否原生执行客体指令（JIT/RWX），"
                 + "再把 Android 17 系统镜像下载到本机，最后从镜像启动。")
                .font(.system(size: 12))
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(14)
        .background(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .fill(GraftTheme.accent.opacity(0.10))
        )
    }

    // MARK: - Conditions

    private var conditionsCard: some View {
        GraftCard(title: "第一步：运行条件", systemImage: "checkmark.shield") {
            VStack(spacing: 10) {
                KeyValueRow(key: "设备", value: "\(engine.deviceModel) · iOS \(Self.osVersion)")
                Divider()
                KeyValueRow(key: "越狱 / 无沙盒",
                            value: engine.jit.source == .jailbroken ? "已检测" : "未检测",
                            valueKind: engine.jit.source == .jailbroken ? .ok : .pending)
                Divider()
                KeyValueRow(key: "运行时代码生成 (RWX)",
                            value: engine.jit.selfCheckPassed ? "自检通过 (movz w0,#42)" : "受限",
                            valueKind: engine.jit.selfCheckPassed ? .ok : .pending)
                Divider()
                KeyValueRow(key: "执行模式", value: engine.modeLabel,
                            valueKind: engine.modeLabel == "—" ? .idle : .ok)
                Divider()
                KeyValueRow(key: "空闲空间",
                            value: Self.freeSpace,
                            valueKind: Self.freeBytes > 4_000_000_000 ? .ok : .pending)
            }
        }
    }

    // MARK: - Download

    private var downloadCard: some View {
        GraftCard(title: "第二步：安装安卓镜像（任意镜像）", systemImage: "arrow.down.circle") {
            VStack(spacing: 12) {
                Text("填入任意安卓镜像直链即可断点续传下载（默认已填 LineageOS 23.2 · Android 16 GSI 直链）。也可直接从「文件」App 导入任意 .img / .erofs / .tar.gz / sparse 镜像。点按钮后才开始下载。7z 包需先解压出 .img 再导入。")
                    .font(.system(size: 12)).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                TextField("安卓镜像直链（http(s)）", text: $urlText)
                    .font(GraftTheme.Type_.monoSmall)
                    .textFieldStyle(.roundedBorder)
                    .autocapitalization(.none)
                    .disableAutocorrection(true)
                    .keyboardType(.URL)

                if downloader.phase != .idle && downloader.phase != .done {
                    ProgressView(value: downloader.progress)
                        .tint(GraftTheme.accent)
                    HStack {
                        Text(downloader.detail).font(.system(size: 11)).foregroundStyle(.secondary)
                        Spacer()
                        if downloader.speed > 0 {
                            Text("\(Int(downloader.speed / 1024 / 1024)) MB/s")
                                .font(GraftTheme.Type_.monoSmall).foregroundStyle(.secondary)
                        }
                    }
                } else if !downloader.detail.isEmpty {
                    Text(downloader.detail)
                        .font(.system(size: 12)).foregroundStyle(.secondary)
                }

                HStack(spacing: 10) {
                    GraftPrimaryButton(
                        title: downloader.phase == .downloading ? "暂停" : (downloader.phase == .paused ? "继续" : "下载镜像"),
                        systemImage: downloader.phase == .downloading ? "pause.fill" : "arrow.down.circle.fill",
                        kind: .ok,
                        enabled: !urlText.isEmpty
                    ) {
                        if downloader.phase == .downloading {
                            downloader.pause()
                        } else {
                            downloader.start(urlString: urlText)
                        }
                    }
                    Button {
                        downloader.cancel()
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                            .font(.system(size: 24))
                            .foregroundStyle(.secondary)
                    }
                }

                GraftPrimaryButton(
                    title: "从本机文件导入（推荐）",
                    systemImage: "folder.badge.plus",
                    kind: .ok
                ) {
                    // Use the in-app filesystem browser: on TrollStore the
                    // system picker can present but never deliver a tap.
                    showLocalBrowser = true
                }

                Button {
                    // Fallback: the system document picker (works on some
                    // setups). Anchored at the App root.
                    importer.showImporter = true
                } label: {
                    Text("或：用系统文件选择器导入")
                        .font(.system(size: 12))
                        .foregroundStyle(GraftTheme.info)
                        .underline()
                }
                .buttonStyle(.plain)

                Text("下载或导入完成后回到「启动」页点「启动 Android」。镜像放入 Documents，启动器优先使用它。任何安卓镜像都可导入，仅识别格式、不因魔数拒绝。若系统文件选择器点不动，请用上面的“从本机文件导入”。")
                    .font(.system(size: 11)).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private func errorBanner(_ msg: String) -> some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(GraftTheme.danger)
            Text(msg).font(.system(size: 12)).foregroundStyle(.secondary)
            Spacer()
        }
        .padding(12)
        .background(RoundedRectangle(cornerRadius: 12).fill(GraftTheme.danger.opacity(0.1)))
    }

    private static var osVersion: String {
        let v = ProcessInfo.processInfo.operatingSystemVersion
        return "\(v.majorVersion).\(v.minorVersion).\(v.patchVersion)"
    }

    private static var freeBytes: Int64 {
        (try? FileManager.default.attributesOfFileSystem(
            forPath: NSHomeDirectory())[.systemFreeSize] as? Int64) ?? 0
    }

    private static var freeSpace: String {
        ByteCountFormatter.string(fromByteCount: freeBytes, countStyle: .file)
    }
}
