import Foundation
import Combine

/// Central facade binding JIT capability, AOT units and the native engine.
/// iOS 16 compatible: `ObservableObject` + `@Published`, not `@Observable`.
final class RuntimeEngine: ObservableObject {

    @Published var log: [String] = []
    @Published var modeLabel = "—"
    @Published var aotBlocks: UInt64 = 0
    /// Version string reported by the linked Rust core.
    @Published private(set) var coreVersion = "unknown"
    /// `hw.machine` identifier, e.g. "iPhone10,3".
    @Published private(set) var deviceModel = "unknown"

    // --- Graphics ------------------------------------------------------------
    @Published private(set) var gpuClass: DeviceGPUClass = .unknown
    /// The single Vulkan driver Graft ships. Not user-selectable.
    @Published private(set) var vulkanBackend: VulkanBackend = .moltenVK
    @Published private(set) var graphicsChain = ""

    let jit = JITManager()
    let aot = AOTManager()

    /// Native-execution self-check state, surfaced to the setup wizard's
    /// device-check step. Forwarded from JITManager's real movz-w0-#42 probe.
    var selfCheckNative: Bool { jit.selfCheckPassed }
    var selfCheckDetail: String {
        jit.selfCheckPassed
            ? "用户态内核自检通过：运行时生成的原生码真执行"
            : jit.detail.isEmpty ? "待检测（到「启动」页运行自检）" : jit.detail
    }

    /// Guards against the repeated `prepare()` calls made by `onAppear` and by
    /// the boot pipeline, so the log does not stack duplicate banners.
    private var prepared = false

    func prepare() {
        guard !prepared else { return }
        prepared = true
        jit.probe()
        let aotStatus = aot.loadManifest()
        gpuClass = GraphicsResolver.detectDeviceClass()
        deviceModel = GraphicsResolver.hardwareModel()
        coreVersion = GraftFFI.version()
        refreshGraphicsChain()
        appendLog("Graft core v\(coreVersion) · \(deviceModel)")
        appendLog(jit.detail)
        if aotStatus.present {
            appendLog("AOT 单元 \(aotStatus.translated) 个，共 \(aotStatus.blocks) 块")
        } else {
            appendLog("未内置 aot-manifest：以解释器/块引擎运行，AOT 数字为 0")
        }
        appendLog("图形后端：\(graphicsChain)")
    }

    private func refreshGraphicsChain() {
        let chain = GraphicsResolver.resolve(device: gpuClass)
        vulkanBackend = chain.vulkan
        graphicsChain = chain.description
    }

    func appendLog(_ line: String) {
        log.append(line)
        if log.count > 400 { log.removeFirst(log.count - 400) }
    }

}
