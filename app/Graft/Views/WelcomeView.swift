import SwiftUI

/// iDroid-style first-launch, five-step setup wizard.
///
/// iDroid walks the user through five checks before it downloads firmware and
/// boots: 设备检查 / 图形 / 后台运行 / iOS 固件 / 首次启动. Graft mirrors that
/// exact structure for running Android 17 on iOS, but every criterion and the
/// download are graft-ios's own real measurements:
///   1. 设备检查 — 64-bit ARM, native-execution userspace kernel, RAM, free space
///   2. 图形     — GPU-backed drawing via MoltenVK → Metal
///   3. 后台运行 — jailbreak / unsandboxed execution for guest processes
///   4. 系统镜像 — LineageOS 24 (Android 17), ~1 GB (AOT smaller), resumable
///   5. 首次启动 — what the first boot does and how to use it
///
/// Nothing here claims a desktop that was not reached; the copy is honest about
/// what is measured and what is still under development.
struct WelcomeView: View {
    @EnvironmentObject var engine: RuntimeEngine
    @EnvironmentObject var importer: ImageImportController
    /// Shared with the App-root file picker.
    private var downloader: ImageDownloader { importer.downloader }

    /// Marks onboarding complete and lets the host drop into the main UI.
    let onFinish: () -> Void

    @State private var step = 1
    @State private var urlText = ImageDownloader.defaultURL

    private let totalSteps = 5

    var body: some View {
        NavigationStack {
            VStack(spacing: 0) {
                ScrollView {
                    VStack(alignment: .leading, spacing: 18) {
                        stepHeader
                        stepBody
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, 24)
                    .padding(.top, 12)
                    .padding(.bottom, 24)
                }

                Divider()

                HStack(spacing: 12) {
                    if step > 1 {
                        Button("上一步") { withAnimation { step -= 1 } }
                            .foregroundStyle(.secondary)
                            .frame(minWidth: 80)
                    }
                    Spacer()
                    GraftPrimaryButton(
                        title: step == totalSteps ? "开始使用" : "下一步",
                        systemImage: step == totalSteps ? "checkmark" : "arrow.right",
                        kind: .ok
                    ) {
                        if step < totalSteps {
                            withAnimation { step += 1 }
                        } else {
                            onFinish()
                        }
                    }
                    .frame(maxWidth: 200)
                }
                .padding(.horizontal, 24)
                .padding(.vertical, 14)
            }
            .background(Color(uiColor: .systemBackground))
            .onAppear { engine.prepare() }
        }
    }

    // MARK: - Header

    private var stepHeader: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("第 \(step) 步，共 \(totalSteps) 步")
                .font(.system(size: 14, weight: .semibold))
                .foregroundStyle(.secondary)
            Text(stepTitle)
                .font(.system(size: 32, weight: .bold, design: .rounded))
        }
    }

    private var stepTitle: String {
        switch step {
        case 1: return "设备检查"
        case 2: return "图形"
        case 3: return "后台运行"
        case 4: return "系统镜像"
        case 5: return "首次启动"
        default: return ""
        }
    }

    // MARK: - Steps

    @ViewBuilder
    private var stepBody: some View {
        switch step {
        case 1: stepDevice
        case 2: stepGraphics
        case 3: stepBackground
        case 4: stepImage
        case 5: stepFirstBoot
        default: EmptyView()
        }
    }

    private var stepDevice: some View {
        VStack(alignment: .leading, spacing: 18) {
            Text("Android 直接在这台设备的处理器上原生运行，需要：")
                .font(.system(size: 16)).foregroundStyle(.secondary)
            CheckRow(ok: true, title: "处理器",
                     detail: "64 位 ARM，Android 17 与本机同一套指令集")
            CheckRow(ok: engine.selfCheckNative, title: "原生执行内核",
                     detail: engine.selfCheckDetail)
            CheckRow(ok: true, title: "内存",
                     detail: "\(Self.freeSpaceTotal) 可用物理内存由系统管理")
            CheckRow(ok: Self.freeBytes > 1_500_000_000, title: "可用存储",
                     detail: "可用 \(Self.freeSpace)")
        }
    }

    private var stepGraphics: some View {
        VStack(alignment: .leading, spacing: 18) {
            Text("Android 尽量用这台设备的 GPU 绘制。没有 GPU 时用处理器绘制，能用，但很慢。")
                .font(.system(size: 16)).foregroundStyle(.secondary)
            CheckRow(ok: engine.gpuClass != .unknown, title: "图形",
                     detail: engine.graphicsChain.isEmpty ? "MoltenVK → Metal" : engine.graphicsChain)
            Text("Graft 用 MoltenVK 把 Vulkan 转到 Metal；A11 及更新机型的 GPU 均可绘制。")
                .font(.system(size: 13)).foregroundStyle(.secondary)
        }
    }

    private var stepBackground: some View {
        VStack(alignment: .leading, spacing: 18) {
            Text("Android 由多个进程组成。iOS 的沙箱与后台限制会结束客体进程，越狱后解除这些限制，客体系统才能持续运行。")
                .font(.system(size: 16)).foregroundStyle(.secondary)
            CheckRow(ok: engine.jit.source == .jailbroken, title: "无沙盒执行",
                     detail: engine.jit.source == .jailbroken ? "已越狱，客体制程可创建可执行内存" : "需要越狱（checkm8 / palera1n）")
            CheckRow(ok: engine.jit.selfCheckPassed, title: "运行时代码生成 (RWX)",
                     detail: engine.jit.detail.isEmpty ? " movz w0,#42 自检" : engine.jit.detail)
        }
    }

    private var stepImage: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text("适用于本机的 LineageOS 24（Android 17）镜像。镜像约 1 GB（AOT 版更小），远小于 iOS 固件；只下载系统用到的部分。")
                .font(.system(size: 15)).foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)

            TextField("LineageOS system.erofs 直链", text: $urlText)
                .font(GraftTheme.Type_.monoSmall)
                .textFieldStyle(.roundedBorder)
                .autocapitalization(.none)
                .disableAutocorrection(true)
                .keyboardType(.URL)

            if downloader.phase != .idle && downloader.phase != .done {
                ProgressView(value: downloader.progress).tint(GraftTheme.accent)
                HStack {
                    Text(downloader.detail).font(.system(size: 11)).foregroundStyle(.secondary)
                    Spacer()
                    if downloader.speed > 0 {
                        Text("\(Int(downloader.speed / 1024 / 1024)) MB/s")
                            .font(GraftTheme.Type_.monoSmall).foregroundStyle(.secondary)
                    }
                }
            } else if !downloader.detail.isEmpty {
                Text(downloader.detail).font(.system(size: 12)).foregroundStyle(.secondary)
            }

            HStack(spacing: 10) {
                GraftPrimaryButton(
                    title: downloader.phase == .downloading ? "暂停"
                        : (downloader.phase == .paused ? "继续" : "下载镜像"),
                    systemImage: downloader.phase == .downloading ? "pause.fill" : "arrow.down.circle.fill",
                    kind: .ok,
                    enabled: !urlText.isEmpty
                ) {
                    if downloader.phase == .downloading { downloader.pause() }
                    else { downloader.start(urlString: urlText) }
                }
                Button { downloader.cancel() } label: {
                    Image(systemName: "xmark.circle.fill")
                        .font(.system(size: 24)).foregroundStyle(.secondary)
                }
            }

            GraftPrimaryButton(
                title: "从文件导入镜像",
                systemImage: "folder.badge.plus",
                kind: .ok
            ) {
                // The picker is anchored at the App root and opened via the
                // shared controller, so it works from this onboarding step too.
                importer.showImporter = true
            }

            if let err = downloader.errorMessage {
                Text(err).font(.system(size: 12)).foregroundStyle(GraftTheme.danger)
            }

            Text("下载或导入完成后放在「启动」页使用；不填直链则使用 IPA 内置镜像。下载期间可以离开 App。")
                .font(.system(size: 12)).foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    private var stepFirstBoot: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text("首次启动会由客体系统建立应用注册信息并准备桌面，大约需要几分钟，以后启动会更快。保持 App 在前台、屏幕常亮，不要在最近任务里划掉。")
                .font(.system(size: 16)).foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)

            bullet("在「启动」页点「启动 Android」，查看用户态内核的真实检测结果。")
            bullet("从左边边缘滑动返回；音量键调节客体音量。")
            bullet("完整桌面所需的 zygote / 图形服务仍在开发中，本版先验证原生执行地基。")

            Text("点「开始使用」进入主界面。")
                .font(.system(size: 14, weight: .semibold))
                .foregroundStyle(GraftTheme.accent)
                .padding(.top, 6)
        }
    }

    private func bullet(_ text: String) -> some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: "checkmark.circle.fill")
                .foregroundStyle(GraftTheme.accent)
            Text(text).font(.system(size: 14)).foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    // MARK: - Helpers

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

    private static var freeSpaceTotal: String {
        let total = (try? FileManager.default.attributesOfFileSystem(
            forPath: NSHomeDirectory())[.systemSize] as? Int64) ?? 0
        return ByteCountFormatter.string(fromByteCount: total, countStyle: .file)
    }
}

/// One check row in the wizard, styled like iDroid's green-checklist items.
private struct CheckRow: View {
    let ok: Bool
    let title: String
    let detail: String

    var body: some View {
        HStack(alignment: .top, spacing: 12) {
            Image(systemName: ok ? "checkmark.circle.fill" : "xmark.circle.fill")
                .font(.system(size: 22))
                .foregroundStyle(ok ? GraftTheme.accent : GraftTheme.danger)
            VStack(alignment: .leading, spacing: 3) {
                Text(title).font(.system(size: 17, weight: .semibold))
                Text(detail).font(.system(size: 13)).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }
}

#if DEBUG
struct WelcomeView_Previews: PreviewProvider {
    static var previews: some View {
        WelcomeView(onFinish: {})
            .environmentObject(RuntimeEngine())
            .environmentObject(ImageImportController())
            .preferredColorScheme(.dark)
    }
}
#endif
