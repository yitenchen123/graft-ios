import SwiftUI
import UniformTypeIdentifiers

/// Graphics chain, execution engine, guest image and guest root.
struct SettingsView: View {
    @EnvironmentObject private var engine: RuntimeEngine
    @EnvironmentObject private var root: RootManager

    @State private var isImportingImage = false
    @State private var errorMessage: String?

    var body: some View {
        NavigationStack {
            List {
                graphicsSection
                engineSection
                imageSection
                rootSection
                aboutSection
            }
            .navigationTitle("设置")
            .fileImporter(isPresented: $isImportingImage,
                          allowedContentTypes: [.data],
                          allowsMultipleSelection: false) { result in
                switch result {
                case .success(let urls):
                    if let url = urls.first { engine.importImage(from: url) }
                case .failure(let error):
                    errorMessage = error.localizedDescription
                }
            }
            .alert("操作失败", isPresented: Binding(
                get: { errorMessage != nil },
                set: { if !$0 { errorMessage = nil } }
            )) {
                Button("好", role: .cancel) {}
            } message: {
                Text(errorMessage ?? "")
            }
        }
    }

    // MARK: - Graphics

    private var graphicsSection: some View {
        Section {
            LabeledContent("设备 GPU", value: engine.gpuClass.rawValue)
            LabeledContent("Vulkan 驱动", value: engine.vulkanBackend.rawValue)
            VStack(alignment: .leading, spacing: 4) {
                Text("OpenGL / GLES")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Text("GL/GLES → Zink → MoltenVK → Metal")
                    .font(.subheadline)
            }
            VStack(alignment: .leading, spacing: 4) {
                Text("Vulkan")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Text("Vulkan → MoltenVK → Metal")
                    .font(.subheadline)
            }
        } header: {
            Text("图形")
        } footer: {
            Text("MoltenVK 走 Metal 2 起，覆盖 A11 / iOS 16 及以上；Zink 把 GL 与 GLES 统一转成 Vulkan，只翻译一次。")
        }
    }

    // MARK: - Execution engine

    private var engineSection: some View {
        Section {
            LabeledContent("当前模式", value: engine.modeLabel)
            LabeledContent("JIT 授权", value: engine.jitSourceLabel)
            LabeledContent("JIT 自检", value: engine.jitSelfCheckPassed ? "通过" : "未通过")
            Button("重新探测 JIT") { engine.probeJIT() }
            Text(engine.jitDetail)
                .font(.caption)
                .foregroundStyle(.secondary)
        } header: {
            Text("执行引擎")
        } footer: {
            Text("AOT 是地基：无 JIT 授权也照常运行；有 JIT 时只在 AOT 基线上叠加热点翻译。")
        }
    }

    // MARK: - Guest image

    private var imageSection: some View {
        Section {
            if let image = engine.imageInfo {
                LabeledContent("来源", value: image.source.rawValue)
                LabeledContent("大小", value: image.sizeDescription)
                LabeledContent("EROFS 校验", value: image.isValid ? "有效" : "无效")
                if let probe = engine.imageProbe {
                    LabeledContent("根目录项", value: "\(probe.rootEntries)")
                    LabeledContent("init", value: probe.hasInit ? "已找到" : "缺失")
                    LabeledContent("libc.so", value: probe.hasLibc ? "已找到" : "缺失")
                }
            } else {
                Text("未找到 system.erofs")
                    .foregroundStyle(GraftTheme.warning)
            }
            Button("导入替换镜像…") { isImportingImage = true }
            if engine.imageInfo?.source == .documents {
                Button("恢复 IPA 内置镜像", role: .destructive) {
                    engine.restoreBundledImage()
                }
            }
        } header: {
            Text("系统镜像")
        } footer: {
            Text("客体是 LineageOS 24（Android 17）的 system.erofs：优先用 IPA 内置的那份，Documents 里的替换镜像优先于它。")
        }
    }

    // MARK: - Guest root

    private var rootSection: some View {
        Section {
            Toggle("启用客体 root", isOn: Binding(
                get: { root.enabled },
                set: { root.configure(enabled: $0) }
            ))
            if root.enabled {
                LabeledContent("已授权应用", value: "\(root.grantedApps.count)")
            }
        } header: {
            Text("客体 root")
        } footer: {
            Text("root 只作用于 Graft 内部的安卓环境，不触碰宿主 iOS。")
        }
    }

    // MARK: - About

    private var aboutSection: some View {
        Section {
            LabeledContent("核心版本", value: GraftFFI.version())
            LabeledContent("设备", value: GraphicsResolver.hardwareModel())
            LabeledContent("系统", value: systemVersion)
            LabeledContent("最低系统", value: "iOS 16 · A11")
        } header: {
            Text("关于")
        } footer: {
            Text("Graft 自研运行时：用户态重建 Linux ABI，客体 arm64 代码同构直通到 A 系列芯片。")
        }
    }

    private var systemVersion: String {
        let version = ProcessInfo.processInfo.operatingSystemVersion
        return "\(version.majorVersion).\(version.minorVersion).\(version.patchVersion)"
    }
}
