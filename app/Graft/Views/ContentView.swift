import SwiftUI

struct ContentView: View {
    @EnvironmentObject var engine: RuntimeEngine
    @State private var showLog = false

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(spacing: 20) {
                    header
                    statusCard
                    capabilityCard
                    graphicsCard
                    startButton
                    infoCard
                }
                .padding()
            }
            .navigationTitle("Graft 嫁接")
            .toolbar {
                ToolbarItem(placement: .navigationBarTrailing) {
                    Button("日志") { showLog = true }
                }
            }
            .sheet(isPresented: $showLog) { LogView().environmentObject(engine) }
            .onAppear { engine.prepare() }
        }
    }

    private var header: some View {
        VStack(spacing: 6) {
            Text("在 iPhone 上运行完整 Android")
                .font(.title2.bold())
            Text("用户态 Linux ABI + AOT/JIT 混合执行引擎")
                .font(.subheadline)
                .foregroundStyle(.secondary)
        }
    }

    private var statusCard: some View {
        HStack {
            Circle()
                .fill(statusColor)
                .frame(width: 12, height: 12)
            VStack(alignment: .leading) {
                Text(engine.phase.rawValue).font(.headline)
                Text("执行模式：\(engine.modeLabel) · AOT \(engine.aotBlocks) 块")
                    .font(.caption).foregroundStyle(.secondary)
            }
            Spacer()
        }
        .padding()
        .background(.thinMaterial, in: RoundedRectangle(cornerRadius: 14))
    }

    private var statusColor: Color {
        switch engine.phase {
        case .running: return .green
        case .booting: return .orange
        case .failed: return .red
        case .idle: return .gray
        }
    }

    private var capabilityCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            Label(engine.jit.source.rawValue, systemImage: "bolt.fill")
            Text(engine.jit.detail)
                .font(.caption).foregroundStyle(.secondary)
            Button("重新探测 JIT") { engine.jit.acquire() }
                .font(.caption)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding()
        .background(.thinMaterial, in: RoundedRectangle(cornerRadius: 14))
    }

    private var graphicsCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            Label("图形渲染后端", systemImage: "rectangle.on.rectangle.angled")
            Text("OpenGL/ES 固定走 Mesa Virgl + Zink（同 Andarium）；Vulkan 驱动可选：")
                .font(.caption).foregroundStyle(.secondary)
            Picker("Vulkan 驱动", selection: Binding(
                get: { engine.vulkanBackend },
                set: { engine.setVulkanBackend($0) }
            )) {
                ForEach(VulkanBackend.allCases) { backend in
                    Text(backend.rawValue).tag(backend)
                }
            }
            .pickerStyle(.segmented)
            Text(engine.vulkanBackend.summary)
                .font(.caption2).foregroundStyle(.secondary)
            Text(engine.graphicsChain)
                .font(.caption2)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            if engine.gpuClass == .legacy && engine.vulkanBackend == .kosmicKrisp {
                Label("本机无 Metal 4，KosmicKrisp 已回退 MoltenVK", systemImage: "exclamationmark.triangle")
                    .font(.caption2).foregroundStyle(.orange)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding()
        .background(.thinMaterial, in: RoundedRectangle(cornerRadius: 14))
    }

    private var startButton: some View {
        Button(action: {
            if engine.phase == .running { engine.stop() } else { engine.start() }
        }) {
            Text(engine.phase == .running ? "停止运行时" : "启动 Android")
                .frame(maxWidth: .infinity)
                .padding()
                .background(engine.phase == .running ? Color.red.opacity(0.8) : Color.blue)
                .foregroundStyle(.white)
                .clipShape(RoundedRectangle(cornerRadius: 14))
        }
    }

    private var infoCard: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("支持设备").font(.headline)
            Text("• 越狱 iPhone X / iOS 16.7（TrollStore 免签，无沙盒直连）")
            Text("• iPhone 17 Pro Max / iOS 26.3（企业证书 / Apple ID 侧载）")
            Text("安装后可选：无 JIT 走纯 AOT，有 JIT 自动叠加 AOT+JIT")
        }
        .font(.caption)
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding()
        .background(.thinMaterial, in: RoundedRectangle(cornerRadius: 14))
    }
}

struct LogView: View {
    @EnvironmentObject var engine: RuntimeEngine
    @Environment(\.dismiss) var dismiss

    var body: some View {
        NavigationStack {
            List(engine.log.indices, id: \.self) { i in
                Text(engine.log[i]).font(.system(.caption, design: .monospaced))
            }
            .navigationTitle("运行日志")
            .toolbar {
                ToolbarItem(placement: .navigationBarTrailing) {
                    Button("完成") { dismiss() }
                }
            }
        }
    }
}
