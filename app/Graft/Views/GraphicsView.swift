import SwiftUI

/// Graphics screen: verifies the shipped Mesa / MoltenVK binaries really load.
///
/// Graft's graphics rule (locked by the user):
/// - OpenGL / OpenGL ES → Mesa Virgl + **Zink** → Vulkan
/// - Vulkan → **MoltenVK only** (Metal 2+, works on A11 / iOS 16)
/// - KosmicKrisp is never used (needs Metal 4 / A14+ / iOS 26)
///
/// This screen does not describe the chain — it dlopen()s each library and
/// shows the measured result plus the Mach-O minimum iOS version.
struct GraphicsView: View {
    @EnvironmentObject var engine: RuntimeEngine
    @EnvironmentObject var probe: GraphicsLibraryProbe

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(spacing: GraftTheme.Metrics.stackSpacing) {
                    chainCard
                    libraryCard
                    backendCard
                }
                .padding(.horizontal, 16)
                .padding(.top, 8)
                .padding(.bottom, 28)
            }
            .background(Color(.systemGroupedBackground))
            .navigationTitle("图形栈")
            .navigationBarTitleDisplayMode(.inline)
            .onAppear { probe.probe() }
        }
    }

    // MARK: - Chain

    private var chainCard: some View {
        GraftCard(title: "渲染链路", systemImage: "point.3.connected.trianglepath.dotted") {
            VStack(spacing: 10) {
                chainRow(
                    title: "OpenGL / OpenGL ES",
                    steps: ["GLES 3.2", "Mesa Zink", "Vulkan", "MoltenVK", "Metal"],
                    note: "Zink 把 GL 翻译为 Vulkan，全设备统一走 MoltenVK 落地 Metal"
                )
                Divider()
                chainRow(
                    title: "Vulkan",
                    steps: ["Vulkan 1.3 子集", "MoltenVK", "Metal"],
                    note: "SPIRV-Cross → MSL，Metal 2 起可用，覆盖 A11 / iOS 16"
                )
            }
        }
    }

    private func chainRow(title: String, steps: [String], note: String) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(title)
                .font(.system(size: 13, weight: .semibold))

            // Wrapping flow of step chips.
            FlowLayout(spacing: 6) {
                ForEach(Array(steps.enumerated()), id: \.offset) { index, step in
                    HStack(spacing: 6) {
                        Text(step)
                            .font(.system(size: 11, weight: .medium, design: .rounded))
                            .padding(.horizontal, 9)
                            .padding(.vertical, 5)
                            .background(
                                Capsule().fill(GraftTheme.accentSoft)
                            )
                            .foregroundStyle(GraftTheme.accent)
                        if index < steps.count - 1 {
                            Image(systemName: "chevron.right")
                                .font(.system(size: 9, weight: .bold))
                                .foregroundStyle(.secondary)
                        }
                    }
                }
            }

            Text(note)
                .font(.system(size: 12))
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    // MARK: - Libraries

    private var libraryCard: some View {
        GraftCard(
            title: "随包二进制",
            systemImage: "shippingbox",
            accessory: AnyView(
                GraftPill(
                    text: probe.probed ? "\(probe.loadedCount)/\(probe.entries.count) 已加载" : "未探测",
                    kind: probe.allLoaded ? .ok : (probe.probed ? .failed : .idle)
                )
            )
        ) {
            if !probe.probed {
                Text("正在 dlopen 校验…")
                    .font(.system(size: 13))
                    .foregroundStyle(.secondary)
            } else {
                VStack(spacing: 0) {
                    ForEach(Array(probe.entries.enumerated()), id: \.element.id) { index, entry in
                        libraryRow(entry)
                        if index < probe.entries.count - 1 {
                            Divider().padding(.leading, 30)
                        }
                    }
                }
            }

            Button {
                probe.probe()
            } label: {
                Label("重新校验", systemImage: "arrow.clockwise")
                    .font(.system(size: 13, weight: .medium))
            }
            .padding(.top, 10)
        }
    }

    private func libraryRow(_ entry: GraphicsLibraryProbe.Entry) -> some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: entry.isOK ? "checkmark.seal.fill" : "xmark.seal.fill")
                .font(.system(size: 16))
                .foregroundStyle(entry.isOK ? GraftTheme.accent : GraftTheme.danger)
                .padding(.top, 1)

            VStack(alignment: .leading, spacing: 3) {
                Text(entry.name)
                    .font(.system(size: 13, weight: .semibold, design: .monospaced))
                HStack(spacing: 8) {
                    if entry.fileSize > 0 {
                        Text(ByteCountFormatter.string(fromByteCount: entry.fileSize,
                                                       countStyle: .file))
                    }
                    if let minIOS = entry.minIOS {
                        Text("min iOS \(minIOS)")
                    }
                }
                .font(GraftTheme.Type_.monoSmall)
                .foregroundStyle(.secondary)

                if !entry.isOK {
                    Text(entry.detail)
                        .font(.system(size: 11))
                        .foregroundStyle(GraftTheme.danger)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            Spacer(minLength: 0)
            GraftPill(text: entry.loadState.rawValue,
                      kind: entry.isOK ? .ok : .failed)
        }
        .padding(.vertical, 9)
    }

    // MARK: - Backend policy

    private var backendCard: some View {
        GraftCard(title: "后端策略", systemImage: "switch.2") {
            VStack(spacing: 10) {
                KeyValueRow(key: "Vulkan 驱动",
                            value: engine.vulkanBackend.rawValue,
                            valueKind: .ok)
                Divider()
                KeyValueRow(key: "OpenGL / GLES",
                            value: "Mesa Virgl + Zink")
                Divider()
                KeyValueRow(key: "KosmicKrisp",
                            value: "已停用（需 Metal 4）",
                            valueKind: .idle)
                Divider()
                KeyValueRow(key: "本机 GPU", value: engine.gpuClass.rawValue)
            }

            Text("MoltenVK 是唯一 Vulkan 后端：Metal 2 起可用，覆盖 iPhone X (A11) 到最新机型。KosmicKrisp 需要 Metal 4（A14+ / iOS 26），无法服务老设备，且与 Mesa 深度绑定。")
                .font(.system(size: 12))
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
                .padding(.top, 4)
        }
    }
}

/// Simple wrapping HStack for the chain chips. iOS 16 has no native flow
/// layout, so this measures and wraps manually.
struct FlowLayout: Layout {
    var spacing: CGFloat = 6

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let maxWidth = proposal.width ?? .infinity
        var rows: [CGFloat] = [0]
        var rowHeights: [CGFloat] = [0]
        var x: CGFloat = 0

        for subview in subviews {
            let size = subview.sizeThatFits(.unspecified)
            if x + size.width > maxWidth, x > 0 {
                rows.append(0)
                rowHeights.append(0)
                x = 0
            }
            x += size.width + spacing
            rows[rows.count - 1] = x
            rowHeights[rowHeights.count - 1] = max(rowHeights[rowHeights.count - 1], size.height)
        }

        let height = rowHeights.reduce(0, +) + spacing * CGFloat(max(rowHeights.count - 1, 0))
        let width = rows.max() ?? 0
        return CGSize(width: min(width, maxWidth), height: height)
    }

    func placeSubviews(in bounds: CGRect,
                       proposal: ProposedViewSize,
                       subviews: Subviews,
                       cache: inout ()) {
        var x = bounds.minX
        var y = bounds.minY
        var rowHeight: CGFloat = 0

        for subview in subviews {
            let size = subview.sizeThatFits(.unspecified)
            if x + size.width > bounds.maxX, x > bounds.minX {
                x = bounds.minX
                y += rowHeight + spacing
                rowHeight = 0
            }
            subview.place(at: CGPoint(x: x, y: y),
                          anchor: .topLeading,
                          proposal: ProposedViewSize(size))
            x += size.width + spacing
            rowHeight = max(rowHeight, size.height)
        }
    }
}
