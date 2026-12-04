import SwiftUI

/// Settings: JIT acquisition, guest root policy, and the honest device
/// coverage matrix. Nothing here overstates what the build can do.
struct SettingsView: View {
    @EnvironmentObject var engine: RuntimeEngine
    @EnvironmentObject var root: RootManager
    @State private var showAbout = false

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(spacing: GraftTheme.Metrics.stackSpacing) {
                    jitCard
                    rootCard
                    coverageCard
                    aboutCard
                }
                .padding(.horizontal, 16)
                .padding(.top, 8)
                .padding(.bottom, 28)
            }
            .background(Color(.systemGroupedBackground))
            .navigationTitle("设置")
            .navigationBarTitleDisplayMode(.inline)
        }
    }

    // MARK: - JIT

    private var jitCard: some View {
        GraftCard(
            title: "JIT 授权",
            systemImage: "bolt.fill",
            accessory: AnyView(
                GraftPill(text: engine.jit.available ? "可用" : "不可用",
                          kind: engine.jit.available ? .ok : .pending)
            )
        ) {
            VStack(alignment: .leading, spacing: 10) {
                Text(engine.jit.detail)
                    .font(.system(size: 13))
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)

                VStack(spacing: 8) {
                    KeyValueRow(key: "授权路径", value: engine.jit.source.rawValue)
                    Divider()
                    KeyValueRow(key: "自检 (movz w0,#42)",
                                value: engine.jit.selfCheckPassed ? "通过" : "未通过",
                                valueKind: engine.jit.selfCheckPassed ? .ok : .pending)
                }

                Button {
                    engine.jit.acquire()
                } label: {
                    Label("重新探测 / 申请 JIT", systemImage: "arrow.clockwise")
                        .font(.system(size: 13, weight: .medium))
                }
                .padding(.top, 2)

                Text("JIT 只是加速层。无 JIT 时 Graft 走 AOT + 块解释器，功能完整不降级。")
                    .font(.system(size: 12))
                    .foregroundStyle(.tertiary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    // MARK: - Root

    private var rootCard: some View {
        GraftCard(title: "客体 root", systemImage: "lock.open") {
            VStack(alignment: .leading, spacing: 10) {
                Toggle(isOn: Binding(
                    get: { root.enabled },
                    set: { root.configure(enabled: $0) }
                )) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("启用客体 root")
                            .font(.system(size: 14, weight: .medium))
                        Text("仅作用于 Graft 内的 Android，不触碰 iOS 系统")
                            .font(.system(size: 12))
                            .foregroundStyle(.secondary)
                    }
                }
                .tint(GraftTheme.accent)

                if root.enabled {
                    Text("已授权 \(root.grantedApps.count) 个应用")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                }
            }
        }
    }

    // MARK: - Device coverage

    private var coverageCard: some View {
        GraftCard(title: "设备覆盖", systemImage: "iphone.gen3") {
            VStack(spacing: 10) {
                coverageRow(device: "iPhone X / A11", os: "iOS 16+",
                            verdict: "图形与执行链支持", kind: .ok)
                Divider()
                coverageRow(device: "iPhone 12 / A14", os: "iOS 16+",
                            verdict: "支持", kind: .ok)
                Divider()
                coverageRow(device: "iPhone 17 Pro Max / A19", os: "iOS 26+",
                            verdict: "支持", kind: .ok)
            }

            Text("图形栈为 MoltenVK-only（Metal 2 起），覆盖 A11 及以上全部机型。部署目标 iOS 16.0，不使用 iOS 17 / iOS 26 专属 API。")
                .font(.system(size: 12))
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
                .padding(.top, 4)
        }
    }

    private func coverageRow(device: String, os: String, verdict: String,
                             kind: GraftTheme.StatusKind) -> some View {
        HStack(spacing: 10) {
            VStack(alignment: .leading, spacing: 1) {
                Text(device)
                    .font(.system(size: 13, weight: .medium))
                Text(os)
                    .font(.system(size: 11))
                    .foregroundStyle(.secondary)
            }
            Spacer(minLength: 0)
            GraftPill(text: verdict, kind: kind)
        }
    }

    // MARK: - About

    private var aboutCard: some View {
        GraftCard(title: "关于", systemImage: "info.circle") {
            VStack(spacing: 10) {
                KeyValueRow(key: "core 版本", value: "v\(engine.coreVersion)", mono: true)
                Divider()
                KeyValueRow(key: "构建版本", value: Self.appVersion, mono: true)
                Divider()
                KeyValueRow(key: "许可", value: "MPL-2.0")
            }

            Text("Graft 把完整的 Android 系统嫁接到 iOS 上：不模拟硬件、不做虚拟化，在用户态重建 Linux ABI，客体 arm64 代码同构直通到 A 系列芯片。")
                .font(.system(size: 12))
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
                .padding(.top, 4)
        }
    }

    private static var appVersion: String {
        let v = Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "0.1.0"
        let b = Bundle.main.infoDictionary?["CFBundleVersion"] as? String ?? "1"
        return "\(v) (\(b))"
    }
}
