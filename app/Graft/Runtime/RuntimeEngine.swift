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
