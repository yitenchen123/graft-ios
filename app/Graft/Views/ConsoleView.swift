import SwiftUI

/// The runtime console: state, the guest screen, the boot sequence and the
/// capabilities the host actually granted.
struct ConsoleView: View {
    @EnvironmentObject private var engine: RuntimeEngine

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(spacing: 16) {
                    heroCard
                    guestScreenCard
                    bootCard
                    metricsGrid
                    capabilityCard
                }
                .padding(.horizontal, 16)
                .padding(.vertical, 12)
            }
            .background(Color(UIColor.systemGroupedBackground).ignoresSafeArea())
            .navigationTitle("控制台")
        }
    }

    // MARK: - Hero

    private var heroCard: some View {
        GraftCard {
            VStack(alignment: .leading, spacing: 14) {
                HStack(alignment: .top) {
                    VStack(alignment: .leading, spacing: 4) {
                        Text("Android 17 · LineageOS 24")
                            .font(.title3.weight(.semibold))
                        Text(subtitle)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Spacer(minLength: 8)
                    StatusPill(text: engine.phase.rawValue, color: phaseColor)
                }

                if let failure = engine.failureMessage {
                    Label(failure, systemImage: "exclamationmark.triangle.fill")
                        .font(.caption)
                        .foregroundStyle(GraftTheme.danger)
                        .fixedSize(horizontal: false, vertical: true)
                }

                PrimaryActionButton(title: actionTitle,
                                    systemImage: actionIcon,
                                    color: engine.phase == .running ? GraftTheme.danger : GraftTheme.accent,
                                    isBusy: engine.phase == .booting) {
                    if engine.phase == .running {
                        engine.stop()
                    } else {
                        engine.start()
                    }
                }
            }
        }
    }

    private var subtitle: String {
        switch engine.phase {
        case .idle:    return "用户态 Linux ABI · AOT/JIT 混合执行"
        case .booting: return "正在启动客体系统…"
        case .running: return "执行模式 \(engine.modeLabel)"
        case .failed:  return "启动在 \(failedStageTitle) 阶段停止"
        }
    }

    private var failedStageTitle: String {
        engine.bootSteps.first { $0.state == .failed }?.title ?? "启动"
    }

    private var phaseColor: Color {
        switch engine.phase {
        case .idle:    return .secondary
        case .booting: return GraftTheme.warning
        case .running: return GraftTheme.accent
        case .failed:  return GraftTheme.danger
        }
    }

    private var actionTitle: String {
        switch engine.phase {
        case .idle:    return "启动 Android"
        case .booting: return "启动中"
        case .running: return "停止运行时"
        case .failed:  return "重试启动"
        }
    }

    private var actionIcon: String {
        engine.phase == .running ? "stop.fill" : "play.fill"
    }

    // MARK: - Guest screen

    private var guestScreenCard: some View {
        GraftCard {
            VStack(alignment: .leading, spacing: 12) {
                CardHeader(title: "客体屏幕",
                           subtitle: "Metal 呈现 · 最多 10 点触控",
                           systemImage: "display")
                ZStack {
                    GuestScreenView(bridge: engine.touchBridge,
                                    isRunning: engine.phase == .running,
                                    onTouches: engine.handleTouches,
                                    onRefreshRate: engine.handleDisplayRefreshRate)
                        .aspectRatio(9.0 / 16.0, contentMode: .fit)
                        .frame(maxWidth: .infinity)
                        .clipShape(RoundedRectangle(cornerRadius: 14, style: .continuous))

                    if engine.phase != .running {
                        VStack(spacing: 8) {
                            Image(systemName: engine.phase == .failed ? "exclamationmark.triangle" : "tv")
                                .font(.title2)
                                .foregroundStyle(.secondary)
                            Text(screenPlaceholder)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .multilineTextAlignment(.center)
                        }
                        .padding()
                    }
                }
            }
        }
    }

    private var screenPlaceholder: String {
        switch engine.phase {
        case .idle:    return "启动后客体画面显示在这里"
        case .booting: return "等待客体合成器输出…"
        case .running: return ""
        case .failed:  return "客体没有画面输出"
        }
    }

    // MARK: - Boot sequence

    private var bootCard: some View {
        GraftCard {
            VStack(alignment: .leading, spacing: 12) {
                CardHeader(title: "启动序列",
                           subtitle: "每一步都由运行时真实回报状态",
                           systemImage: "list.bullet.rectangle")
                VStack(alignment: .leading, spacing: 10) {
                    ForEach(engine.bootSteps) { step in
                        BootStepRow(step: step)
                    }
                }
            }
        }
    }

    // MARK: - Metrics

    private var metricsGrid: some View {
        GraftCard {
            VStack(alignment: .leading, spacing: 12) {
                CardHeader(title: "运行指标", systemImage: "gauge")
                Grid(horizontalSpacing: 10, verticalSpacing: 10) {
                    GridRow {
                        MetricTile(title: "执行模式",
                                   value: engine.modeLabel,
                                   systemImage: "cpu")
                        MetricTile(title: "AOT 块",
                                   value: "\(engine.aotBlocks)",
                                   systemImage: "shippingbox")
                    }
                    GridRow {
                        MetricTile(title: "刷新率",
                                   value: "\(Int(engine.displayRefreshRate)) Hz",
                                   systemImage: "speedometer")
                        MetricTile(title: "触点",
                                   value: "\(engine.activeTouches)",
                                   systemImage: "hand.point.up.left")
                    }
                }
            }
        }
    }

    // MARK: - Capabilities

    private var capabilityCard: some View {
        GraftCard {
            VStack(alignment: .leading, spacing: 12) {
                CardHeader(title: "能力",
                           subtitle: engine.graphicsChain,
                           systemImage: "bolt.horizontal")
                chips
                VStack(alignment: .leading, spacing: 4) {
                    Text(engine.jitSourceLabel)
                        .font(.subheadline.weight(.medium))
                    Text(engine.jitDetail)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                Button("重新探测 JIT") { engine.probeJIT() }
                    .font(.subheadline)
                    .buttonStyle(.bordered)
            }
        }
    }

    private var chips: some View {
        let hasAOT = engine.capabilityBits & 0b001 != 0
        let hasJIT = engine.capabilityBits & 0b010 != 0
        let hasInterpreter = engine.capabilityBits & 0b100 != 0
        return ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                CapabilityChip(title: "AOT", enabled: hasAOT)
                CapabilityChip(title: "JIT", enabled: hasJIT)
                CapabilityChip(title: "解释器", enabled: hasInterpreter)
                CapabilityChip(title: "Zink", enabled: true)
                CapabilityChip(title: "MoltenVK", enabled: true)
            }
            .padding(.vertical, 1)
        }
    }
}
