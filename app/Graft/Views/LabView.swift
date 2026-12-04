import SwiftUI

/// Execution lab: run real AArch64 ELFs through the self-developed core and
/// see measured results. This is the honest proof of what the Graft runtime
/// can do on this device right now — interpreter, block engine, and native
/// passthrough coverage.
struct LabView: View {
    @EnvironmentObject var lab: ExecutionLab
    @State private var sample: ExecutionLab.Sample = .hello

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(spacing: GraftTheme.Metrics.stackSpacing) {
                    if !lab.hasFixtures {
                        fixtureBanner
                    }
                    sampleCard
                    actionCard
                    if let coverage = lab.coverage {
                        coverageCard(coverage)
                    }
                    if !lab.runs.isEmpty {
                        resultsCard
                    }
                }
                .padding(.horizontal, 16)
                .padding(.top, 8)
                .padding(.bottom, 28)
            }
            .background(Color(.systemGroupedBackground))
            .navigationTitle("执行实验室")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .navigationBarTrailing) {
                    Button("清空") { lab.clear() }
                        .disabled(lab.runs.isEmpty && lab.coverage == nil)
                }
            }
        }
    }

    // MARK: - Fixture notice

    private var fixtureBanner: some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: "info.circle.fill")
                .foregroundStyle(GraftTheme.info)
            VStack(alignment: .leading, spacing: 3) {
                Text("未检测到测试固件")
                    .font(.system(size: 13, weight: .semibold))
                Text("hello.elf / syscalls.elf 需由 CI 复制到 app bundle 的 Fixtures 目录。核心执行链本身已链接，可通过下方按钮验证。")
                    .font(.system(size: 12))
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Spacer(minLength: 0)
        }
        .padding(14)
        .background(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .fill(GraftTheme.info.opacity(0.09))
        )
    }

    // MARK: - Sample picker

    private var sampleCard: some View {
        GraftCard(title: "测试固件", systemImage: "doc.text") {
            VStack(spacing: 8) {
                ForEach(ExecutionLab.Sample.allCases) { item in
                    Button {
                        sample = item
                    } label: {
                        HStack(alignment: .top, spacing: 10) {
                            Image(systemName: sample == item
                                  ? "largecircle.fill.circle" : "circle")
                                .font(.system(size: 17))
                                .foregroundStyle(sample == item ? GraftTheme.accent : .secondary)
                            VStack(alignment: .leading, spacing: 2) {
                                Text(item.title)
                                    .font(.system(size: 13, weight: .semibold, design: .monospaced))
                                    .foregroundStyle(.primary)
                                Text(item.blurb)
                                    .font(.system(size: 12))
                                    .foregroundStyle(.secondary)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                            Spacer(minLength: 0)
                        }
                        .padding(.vertical, 6)
                    }
                    .buttonStyle(.plain)
                }
            }
        }
    }

    // MARK: - Actions

    private var actionCard: some View {
        GraftCard(title: "运行", systemImage: "play.rectangle") {
            VStack(spacing: 10) {
                Button {
                    lab.run(sample, blockEngine: false)
                } label: {
                    actionRow(title: "单步解释器",
                              subtitle: "逐指令解释，零可执行内存，任何设备可用",
                              icon: "forward.frame")
                }
                .buttonStyle(.plain)
                .disabled(lab.isRunning)

                Button {
                    lab.run(sample, blockEngine: true)
                } label: {
                    actionRow(title: "块解释器",
                              subtitle: "预解码基本块 + L1 缓存，免 JIT 的快路径",
                              icon: "square.stack.3d.up")
                }
                .buttonStyle(.plain)
                .disabled(lab.isRunning)

                Button {
                    lab.measureCoverage(sample)
                } label: {
                    actionRow(title: "原生直通覆盖率",
                              subtitle: "测量入口代码有多少能直接在 A 系列芯片上原生执行",
                              icon: "bolt.horizontal")
                }
                .buttonStyle(.plain)
                .disabled(lab.isRunning)
            }

            if lab.isRunning {
                ProgressView()
                    .padding(.top, 8)
            }
            if let err = lab.lastError {
                Text(err)
                    .font(.system(size: 12))
                    .foregroundStyle(GraftTheme.danger)
                    .padding(.top, 6)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private func actionRow(title: String, subtitle: String, icon: String) -> some View {
        HStack(spacing: 12) {
            Image(systemName: icon)
                .font(.system(size: 16, weight: .semibold))
                .foregroundStyle(GraftTheme.accent)
                .frame(width: 34, height: 34)
                .background(Circle().fill(GraftTheme.accentSoft))
            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                    .font(.system(size: 14, weight: .semibold))
                    .foregroundStyle(.primary)
                Text(subtitle)
                    .font(.system(size: 12))
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Spacer(minLength: 0)
            Image(systemName: "chevron.right")
                .font(.system(size: 11, weight: .semibold))
                .foregroundStyle(.tertiary)
        }
        .padding(.vertical, 8)
        .padding(.horizontal, 12)
        .background(
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .fill(Color(.tertiarySystemGroupedBackground))
        )
    }

    // MARK: - Coverage

    private func coverageCard(_ c: ExecutionLab.CoverageReport) -> some View {
        GraftCard(title: "原生直通覆盖率", systemImage: "bolt.horizontal.fill") {
            VStack(alignment: .leading, spacing: 12) {
                HStack(alignment: .firstTextBaseline, spacing: 4) {
                    Text(String(format: "%.1f", c.percent))
                        .font(.system(size: 34, weight: .bold, design: .rounded))
                        .foregroundStyle(GraftTheme.accent)
                    Text("%")
                        .font(.system(size: 16, weight: .semibold, design: .rounded))
                        .foregroundStyle(.secondary)
                    Spacer()
                    GraftPill(text: "实测", kind: .ok, systemImage: "checkmark")
                }

                ProgressView(value: min(c.percent / 100, 1))
                    .tint(GraftTheme.accent)

                LazyVGrid(columns: [GridItem(.flexible(), spacing: 8),
                                    GridItem(.flexible(), spacing: 8),
                                    GridItem(.flexible(), spacing: 8)], spacing: 8) {
                    MetricTile(value: "\(c.total)", label: "总指令")
                    MetricTile(value: "\(c.verbatim)", label: "原样直通", kind: .ok)
                    MetricTile(value: "\(c.relocated)", label: "重定位")
                    MetricTile(value: "\(c.internalBranch)", label: "内部跳转")
                    MetricTile(value: "\(c.returns)", label: "返回")
                    MetricTile(value: "\(c.boundary)", label: "边界回退", kind: .pending)
                }

                Text("由 graft_jit_coverage() 对入口代码实测：原样直通与内部跳转可在 A 系列 CPU 上原生执行，边界指令回退解释器。")
                    .font(.system(size: 12))
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    // MARK: - Results

    private var resultsCard: some View {
        GraftCard(title: "运行结果", systemImage: "list.bullet.rectangle") {
            VStack(spacing: 10) {
                ForEach(lab.runs) { run in
                    runRow(run)
                }
            }
        }
    }

    private func runRow(_ run: ExecutionLab.RunResult) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Image(systemName: run.succeeded ? "checkmark.circle.fill" : "xmark.circle.fill")
                    .foregroundStyle(run.succeeded ? GraftTheme.accent : GraftTheme.danger)
                Text(run.sample.rawValue)
                    .font(.system(size: 12, weight: .semibold, design: .monospaced))
                GraftPill(text: run.engine, kind: .idle)
                Spacer(minLength: 0)
                Text(String(format: "%.1f ms", run.elapsed * 1000))
                    .font(GraftTheme.Type_.monoSmall)
                    .foregroundStyle(.secondary)
            }

            if !run.output.isEmpty {
                Text(run.output.trimmingCharacters(in: .whitespacesAndNewlines))
                    .font(GraftTheme.Type_.mono)
                    .padding(9)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(
                        RoundedRectangle(cornerRadius: 8, style: .continuous)
                            .fill(Color(.tertiarySystemGroupedBackground))
                    )
            }

            HStack(spacing: 12) {
                Text("exit \(run.exitCode)")
                if run.blockHits + run.blockMisses > 0 {
                    Text("块命中 \(run.blockHits)/\(run.blockHits + run.blockMisses)")
                    Text(String(format: "%.0f%%", run.hitRate * 100))
                }
            }
            .font(GraftTheme.Type_.monoSmall)
            .foregroundStyle(.secondary)
        }
        .padding(.vertical, 8)
        .padding(.horizontal, 12)
        .background(
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .fill(Color(.tertiarySystemGroupedBackground).opacity(0.6))
        )
    }
}
