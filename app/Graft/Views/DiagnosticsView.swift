import SwiftUI
import UIKit

/// Self-test, JIT detail, AOT units and the runtime log.
struct DiagnosticsView: View {
    @EnvironmentObject private var engine: RuntimeEngine

    @State private var onlyProblems = false

    private var entries: [RuntimeEngine.LogEntry] {
        onlyProblems ? engine.log.filter { $0.level != .info } : engine.log
    }

    var body: some View {
        NavigationStack {
            List {
                selfTestSection
                jitSection
                aotSection
                logSection
            }
            .navigationTitle("诊断")
            .toolbar {
                ToolbarItem(placement: .navigationBarTrailing) {
                    Menu {
                        Toggle("只看警告与错误", isOn: $onlyProblems)
                        Button("清空日志") { engine.clearLog() }
                        Button("复制日志") { UIPasteboard.general.string = plainTextLog }
                    } label: {
                        Label("更多", systemImage: "ellipsis.circle")
                    }
                }
            }
        }
    }

    // MARK: - Self-test

    private var selfTestSection: some View {
        Section {
            Button("运行执行自检") { engine.runSelfTest() }
            if let result = engine.selfTest {
                LabeledContent("结果", value: result.passed ? "通过" : "失败")
                LabeledContent("退出码", value: "\(result.exitCode)")
                LabeledContent("客体输出", value: result.output.isEmpty ? "—" : result.output)
                LabeledContent("块缓存", value: "命中 \(result.blockHits) · 解码 \(result.blockMisses)")
                if let coverage = result.coverage {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("原生直通覆盖 \(String(format: "%.1f", coverage.percent))%")
                            .font(.subheadline)
                        ProgressView(value: coverage.percent, total: 100)
                            .tint(GraftTheme.accent)
                        Text("逐字直通 \(coverage.verbatim) · 重定位 \(coverage.relocated) · "
                             + "内部分支 \(coverage.internalBranch) · 返回 \(coverage.returns) · "
                             + "边界 \(coverage.boundary)")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    .padding(.vertical, 2)
                }
            }
        } header: {
            Text("执行自检")
        } footer: {
            Text("用内置的 AArch64 固件真实跑一遍块解释器，并测量有多少指令可以原生直通。")
        }
    }

    // MARK: - JIT

    private var jitSection: some View {
        Section {
            LabeledContent("授权路径", value: engine.jitSourceLabel)
            LabeledContent("自检", value: engine.jitSelfCheckPassed ? "movz w0,#42 通过" : "未通过")
            LabeledContent("可用", value: engine.jitAvailable ? "是" : "否")
            Text(engine.jitDetail)
                .font(.caption)
                .foregroundStyle(.secondary)
        } header: {
            Text("JIT")
        }
    }

    // MARK: - AOT

    private var aotSection: some View {
        Section {
            ForEach(engine.aotUnits) { unit in
                HStack {
                    Image(systemName: unit.translated ? "checkmark.circle.fill" : "circle.dashed")
                        .foregroundStyle(unit.translated ? GraftTheme.accent : Color.secondary)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(unit.name)
                            .font(.subheadline)
                        Text("\(unit.blocks) 块")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
            }
        } header: {
            Text("AOT 单元（\(engine.aotUnits.count)）")
        }
    }

    // MARK: - Log

    private var logSection: some View {
        Section {
            if entries.isEmpty {
                Text(onlyProblems ? "没有警告或错误" : "暂无日志")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                ForEach(entries) { entry in
                    HStack(alignment: .top, spacing: 8) {
                        Text(Self.timeFormatter.string(from: entry.date))
                            .font(.system(.caption2, design: .monospaced))
                            .foregroundStyle(.secondary)
                        Text(entry.message)
                            .font(.system(.caption, design: .monospaced))
                            .foregroundStyle(color(for: entry.level))
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
            }
        } header: {
            Text("运行日志（\(entries.count)）")
        }
    }

    private func color(for level: RuntimeEngine.LogEntry.Level) -> Color {
        switch level {
        case .info:  return .primary
        case .warn:  return GraftTheme.warning
        case .error: return GraftTheme.danger
        }
    }

    private var plainTextLog: String {
        engine.log
            .map { "\(Self.timeFormatter.string(from: $0.date)) [\($0.level.rawValue)] \($0.message)" }
            .joined(separator: "\n")
    }

    private static let timeFormatter: DateFormatter = {
        let formatter = DateFormatter()
        formatter.dateFormat = "HH:mm:ss"
        return formatter
    }()
}
