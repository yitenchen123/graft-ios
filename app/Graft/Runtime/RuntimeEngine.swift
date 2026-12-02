import Foundation
import Combine

/// Central facade binding JIT capability, AOT units and the native engine.
/// iOS 16 compatible: `ObservableObject` + `@Published`, not `@Observable`.
final class RuntimeEngine: ObservableObject {

    enum Phase: String {
        case idle = "未启动"
        case booting = "启动客体系统"
        case running = "运行中"
        case failed = "失败"
    }

    @Published var phase: Phase = .idle
    @Published var log: [String] = []
    @Published var modeLabel = "—"
    @Published var aotBlocks: UInt64 = 0

    // --- Graphics backend switch -------------------------------------------
    @Published var gpuClass: DeviceGPUClass = .unknown
    @Published var vulkanBackend: VulkanBackend = .moltenVK
    @Published var graphicsChain = ""

    let jit = JITManager()
    let aot = AOTManager()

    /// Opaque native engine handle. Kept as `Int` to avoid Sendable issues.
    private var engineHandle: UnsafeMutableRawPointer?

    func prepare() {
        jit.probe()
        aot.loadManifest()
        gpuClass = GraphicsResolver.detectDeviceClass()
        vulkanBackend = GraphicsResolver.restoredPreference(device: gpuClass)
        refreshGraphicsChain()
        appendLog("Graft core v\(GraftFFI.version())")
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

    /// Start the guest Android system. On stock iOS this is AOT-only; on a
    /// jailbroken or JIT-granted host it negotiates AOT+JIT automatically.
    func start() {
        phase = .booting
        appendLog("启动 Graft 客体运行时…")

        let handle = GraftFFI.makeEngine(aotUnits: Int32(aot.translatedCount),
                                         jitAvailable: jit.available)
        engineHandle = handle

        let mode = GraftFFI.negotiate(handle, jitAvailable: jit.available)
        modeLabel = mode.label
        aotBlocks = GraftFFI.aotBlocks(handle)
        appendLog("执行模式：\(mode.label)（AOT \(aotBlocks) 块）")

        // Boot the guest with the negotiated AOT/JIT capability bits.
        let caps = GraftFFI.capabilities(handle)
        DispatchQueue.global(qos: .userInitiated).async {
            GuestBoot.boot(capabilities: caps) { [weak self] result in
                DispatchQueue.main.async {
                    switch result {
                    case .success(let message):
                        self?.phase = .running
                        self?.appendLog(message)
                    case .failure(let error):
                        self?.phase = .failed
                        self?.appendLog("启动失败：\(error.localizedDescription)")
                    }
                }
            }
        }
    }

    func stop() {
        if let handle = engineHandle {
            GraftFFI.freeEngine(handle)
            engineHandle = nil
        }
        phase = .idle
        appendLog("运行时已停止")
    }

    func appendLog(_ line: String) {
        log.append(line)
        if log.count > 400 { log.removeFirst(log.count - 400) }
    }

    deinit {
        if let handle = engineHandle { GraftFFI.freeEngine(handle) }
    }
}
