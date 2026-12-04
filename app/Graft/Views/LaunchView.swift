import SwiftUI

/// Home screen: the launch console.
///
/// Answers three questions at a glance — what device am I on, what can this
/// runtime do here, and how far did the last boot get. The boot button drives
/// the real pipeline in `BootCoordinator`.
struct LaunchView: View {
    @EnvironmentObject var engine: RuntimeEngine
    @EnvironmentObject var boot: BootCoordinator
    @EnvironmentObject var probe: GraphicsLibraryProbe

    @State private var showLog = false

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(spacing: GraftTheme.Metrics.stackSpacing) {
                    hero
                    deviceCard
                    bootCard
                    if let reason = boot.blockingReason {
                        honestBanner(reason)
                    }
                    runtimeCard
                }
                .padding(.horizontal, 16)
                .padding(.top, 8)
                .padding(.bottom, 28)
            }
            .background(Color(.systemGroupedBackground))
            .navigationTitle("Graft")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .navigationBarTrailing) {
                    Button {
                        showLog = true
                    } label: {
                        Image(systemName: "terminal")
                    }
                    .accessibilityLabel("运行日志")
                }
            }
            .sheet(isPresented: $showLog) {
                LogView().environmentObject(engine)
            }
            .onAppear {
                engine.prepare()
                probe.probe()
            }
        }
    }

    // MARK: - Hero

    private var hero: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack(alignment: .top) {
                VStack(alignment: .leading, spacing: 4) {
                    Text("在 iPhone 上跑 Android 17")
                        .font(.system(size: 26, weight: .bold, design: .rounded))
                    Text("用户态重建 Linux ABI · AOT/JIT 混合执行")
                        .font(.system(size: 14))
                        .foregroundStyle(.secondary)
                }
                Spacer(minLength: 0)
                StatusDot(kind: heroKind, size: 11, pulsing: boot.isBooting)
                    .padding(.top, 6)
            }

            HStack(spacing: 8) {
                GraftPill(text: engine.modeLabel == "—" ? "待协商" : engine.modeLabel,
                          kind: engine.modeLabel == "—" ? .idle : .ok,
                          systemImage: "cpu")
                GraftPill(text: "iOS \(Self.systemVersion)",
                          kind: .idle,
                          systemImage: "iphone")
                GraftPill(text: engine.gpuClass.shortLabel,
                          kind: .idle,
                          systemImage: "memorychip")
            }
        }
        .padding(18)
        .background(
            RoundedRectangle(cornerRadius: 20, style: .continuous)
                .fill(
                    LinearGradient(
                        colors: [GraftTheme.accentSoft, Color(.secondarySystemGroupedBackground)],
                        startPoint: .topLeading,
                        endPoint: .bottomTrailing
                    )
                )
        )
        .overlay(
            RoundedRectangle(cornerRadius: 20, style: .continuous)
                .strokeBorder(GraftTheme.accent.opacity(0.22), lineWidth: 1)
        )
    }

    private var heroKind: GraftTheme.StatusKind {
        if boot.isBooting { return .active }
        if boot.guestRunning { return .ok }
        if boot.blockingReason != nil { return .pending }
        return .idle
    }

    // MARK: - Device

    private var deviceCard: some View {
        GraftCard(title: "本机能力", systemImage: "iphone.gen3") {
            VStack(spacing: 10) {
                KeyValueRow(key: "设备型号", value: engine.deviceModel, mono: true)
                Divider()
                KeyValueRow(key: "系统版本", value: "iOS \(Self.systemVersion)")
                Divider()
                KeyValueRow(key: "GPU 级别", value: engine.gpuClass.rawValue)
                Divider()
                KeyValueRow(key: "JIT 授权",
                            value: engine.jit.available ? engine.jit.source.rawValue : "不可用",
                            valueKind: engine.jit.available ? .ok : .pending)
                Divider()
                KeyValueRow(key: "运行时代码生成",
                            value: engine.jit.selfCheckPassed ? "自检通过" : "受限",
                            valueKind: engine.jit.selfCheckPassed ? .ok : .pending)
            }
        }
    }

    // MARK: - Boot pipeline

    private var bootCard: some View {
        GraftCard(title: "启动流水线", systemImage: "list.bullet.vertical") {
            VStack(spacing: 0) {
                ForEach(Array(BootCoordinator.Stage.allCases.enumerated()), id: \.element.id) { index, stage in
                    stageRow(stage, isLast: index == BootCoordinator.Stage.allCases.count - 1)
                }
            }

            if boot.isBooting {
                ProgressView(value: boot.progress)
                    .tint(GraftTheme.accent)
                    .padding(.top, 12)
            }

            GraftPrimaryButton(
                title: boot.isBooting ? "启动中…" : "启动 Android",
                systemImage: boot.isBooting ? "hourglass" : "play.fill",
                kind: boot.isBooting ? .pending : .ok,
                enabled: !boot.isBooting
            ) {
                boot.boot()
            }
            .padding(.top, 14)
        }
    }

    private func stageRow(_ stage: BootCoordinator.Stage, isLast: Bool) -> some View {
        let state = boot.state(for: stage)
        return HStack(alignment: .top, spacing: 12) {
            VStack(spacing: 0) {
                stageIcon(state)
                if !isLast {
                    Rectangle()
                        .fill(stageConnectorColor(state))
                        .frame(width: 2, height: 26)
                        .padding(.vertical, 2)
                }
            }
            VStack(alignment: .leading, spacing: 2) {
                Text(stage.title)
                    .font(.system(size: 14, weight: .semibold))
                Text(stageMessage(state, fallback: stage.detail))
                    .font(.system(size: 12))
                    .foregroundStyle(stageMessageColor(state))
                    .fixedSize(horizontal: false, vertical: true)
            }
            .padding(.bottom, isLast ? 0 : 10)
            Spacer(minLength: 0)
        }
    }

    @ViewBuilder
    private func stageIcon(_ state: BootCoordinator.StageState) -> some View {
        switch state {
        case .pending:
            Circle()
                .strokeBorder(Color.secondary.opacity(0.35), lineWidth: 1.5)
                .frame(width: 20, height: 20)
        case .running:
            ProgressView()
                .controlSize(.mini)
                .frame(width: 20, height: 20)
        case .done:
            Image(systemName: "checkmark.circle.fill")
                .font(.system(size: 19))
                .foregroundStyle(GraftTheme.accent)
        case .failed:
            Image(systemName: "xmark.circle.fill")
                .font(.system(size: 19))
                .foregroundStyle(GraftTheme.danger)
        case .skipped:
            Image(systemName: "minus.circle.fill")
                .font(.system(size: 19))
                .foregroundStyle(GraftTheme.warn)
        }
    }

    private func stageConnectorColor(_ state: BootCoordinator.StageState) -> Color {
        switch state {
        case .done: return GraftTheme.accent.opacity(0.45)
        case .failed: return GraftTheme.danger.opacity(0.35)
        case .skipped: return GraftTheme.warn.opacity(0.35)
        case .running, .pending: return Color.secondary.opacity(0.2)
        }
    }

    private func stageMessage(_ state: BootCoordinator.StageState, fallback: String) -> String {
        switch state {
        case .pending, .running: return fallback
        case .done(let m), .failed(let m), .skipped(let m): return m
        }
    }

    private func stageMessageColor(_ state: BootCoordinator.StageState) -> Color {
        switch state {
        case .failed: return GraftTheme.danger
        case .skipped: return GraftTheme.warn
        case .done: return .secondary
        case .pending, .running: return .secondary
        }
    }

    // MARK: - Honest banner

    private func honestBanner(_ reason: String) -> some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: "exclamationmark.triangle.fill")
                .font(.system(size: 15, weight: .semibold))
                .foregroundStyle(GraftTheme.warn)
            VStack(alignment: .leading, spacing: 3) {
                Text("未进入 Android 桌面")
                    .font(.system(size: 13, weight: .semibold))
                Text(reason)
                    .font(.system(size: 12))
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Spacer(minLength: 0)
        }
        .padding(14)
        .background(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .fill(GraftTheme.warn.opacity(0.1))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .strokeBorder(GraftTheme.warn.opacity(0.3), lineWidth: 1)
        )
    }

    // MARK: - Runtime counters

    private var runtimeCard: some View {
        GraftCard(title: "自研内核计数", systemImage: "gauge.with.dots.needle.bottom.50percent") {
            LazyVGrid(columns: [GridItem(.flexible(), spacing: 10),
                                GridItem(.flexible(), spacing: 10)], spacing: 10) {
                MetricTile(value: "\(engine.aot.translatedCount)", label: "AOT 单元")
                MetricTile(value: "\(engine.aot.totalBlocks)", label: "AOT 块")
                MetricTile(value: engine.modeLabel, label: "执行模式")
                MetricTile(value: "\(probe.loadedCount)/\(max(probe.entries.count, 4))",
                           label: "图形库已加载",
                           kind: probe.allLoaded ? .ok : .pending)
            }
            Text("core v\(engine.coreVersion) · 全部数值由 Rust core 实测返回")
                .font(GraftTheme.Type_.monoSmall)
                .foregroundStyle(.secondary)
                .padding(.top, 4)
        }
    }

    private static var systemVersion: String {
        let v = ProcessInfo.processInfo.operatingSystemVersion
        return "\(v.majorVersion).\(v.minorVersion)"
    }
}
