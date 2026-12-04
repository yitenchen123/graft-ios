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

    // --- Graphics backend switch -------------------------------------------
    @Published var gpuClass: DeviceGPUClass = .unknown
    @Published var vulkanBackend: VulkanBackend = .moltenVK
    @Published var graphicsChain = ""

    let jit = JITManager()
    let aot = AOTManager()

    /// Guards against the repeated `prepare()` calls made by `onAppear` and by
    /// the boot pipeline, so the log does not stack duplicate banners.
    private var prepared = false

    func prepare() {
        guard !prepared else { return }
        prepared = true
        jit.probe()
        aot.loadManifest()
        gpuClass = GraphicsResolver.detectDeviceClass()
        vulkanBackend = GraphicsResolver.restoredPreference(device: gpuClass)
        deviceModel = GraphicsResolver.hardwareModel()
        coreVersion = GraftFFI.version()
        refreshGraphicsChain()
        appendLog("Graft core v\(coreVersion) · \(deviceModel)")
        appendLog(jit.detail)
        appendLog("AOT 单元 \(aot.translatedCount) 个，共 \(aot.totalBlocks) 块")
        appendLog("图形后端：\(graphicsChain)")
    }

    /// User flipped the Vulkan backend switch. Persist + re-negotiate against
    /// the real device class (A11–A13 never get KosmicKrisp/Metal 4).
    func setVulkanBackend(_ backend: VulkanBackend) {
        vulkanBackend = backend
        GraphicsResolver.persist(backend)
        refreshGraphicsChain()
        appendLog("切换 Vulkan 后端：\(graphicsChain)")
    }

    private func refreshGraphicsChain() {
        let chain = GraphicsResolver.resolve(requested: vulkanBackend, device: gpuClass)
        // Reflect the *effective* backend so the UI never lies about what runs.
        vulkanBackend = chain.effective
        graphicsChain = chain.description
    }

    func appendLog(_ line: String) {
        log.append(line)
        if log.count > 400 { log.removeFirst(log.count - 400) }
    }

}
