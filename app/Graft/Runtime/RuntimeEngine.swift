import Foundation
import Combine

/// Central facade binding JIT capability, AOT units, the guest boot sequence
/// and the native engine. iOS 16 compatible: `ObservableObject` +
/// `@Published`, not `@Observable`.
///
/// Nested managers (`JITManager`, `AOTManager`) are mirrored into published
/// properties here, because SwiftUI does not observe an `ObservableObject`
/// nested inside another one.
final class RuntimeEngine: ObservableObject {

    enum Phase: String {
        case idle = "未启动"
        case booting = "启动中"
        case running = "运行中"
        case failed = "启动失败"
    }

    struct LogEntry: Identifiable {
        enum Level: String { case info, warn, error }

        let id = UUID()
        let date: Date
        let level: Level
        let message: String
    }

    /// Result of the in-app execution self-test on the bundled fixture ELF.
    struct SelfTestResult {
        let output: String
        let exitCode: Int32
        let errorCode: Int32
        let blockHits: UInt64
        let blockMisses: UInt64
        let coverage: GraftFFI.JitCoverage?

        var passed: Bool { errorCode == 0 && exitCode == 0 }
    }

    @Published private(set) var phase: Phase = .idle
    @Published private(set) var bootSteps: [GuestBoot.Step] = GuestBoot.Stage.allCases.map {
        GuestBoot.Step(stage: $0, detail: "", state: .pending)
    }
    @Published private(set) var failureMessage: String?
    @Published private(set) var log: [LogEntry] = []

    @Published private(set) var modeLabel = "—"
    @Published private(set) var aotBlocks: UInt64 = 0
    @Published private(set) var capabilityBits: Int32 = 0

    @Published private(set) var imageInfo: GuestBoot.ImageInfo?
    @Published private(set) var selfTest: SelfTestResult?
    @Published private(set) var activeTouches = 0
    @Published private(set) var displayRefreshRate: Double = 60

    // --- Graphics ----------------------------------------------------------
    @Published private(set) var gpuClass: DeviceGPUClass = .unknown
    @Published private(set) var vulkanBackend: VulkanBackend = .moltenVK
    @Published private(set) var graphicsChain = ""

    // --- Mirrored capability state ----------------------------------------
    @Published private(set) var jitAvailable = false
    @Published private(set) var jitSourceLabel = ""
    @Published private(set) var jitDetail = ""
    @Published private(set) var jitSelfCheckPassed = false
    @Published private(set) var aotUnits: [AOTUnit] = []

    let jit = JITManager()
    let aot = AOTManager()
    let touchBridge = MultiTouchBridge()

    /// What the core's EROFS reader found in the current image.
    var imageProbe: GraftFFI.ImageProbe? { imageInfo?.probe }

    /// Opaque native engine handle.
    private var engineHandle: UnsafeMutableRawPointer?

    // MARK: - Lifecycle

    func prepare() {
        jit.probe()
        aot.loadManifest()
        gpuClass = GraphicsResolver.detectDeviceClass()
        vulkanBackend = GraphicsResolver.restoredPreference(device: gpuClass)
        refreshGraphicsChain()
        refreshImage()
        appendLog("Graft core v\(GraftFFI.version())", level: .info)
        appendLog("图形链路：\(graphicsChain)", level: .info)
        // Both managers publish on the next main-queue turn; mirror them after.
        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            self.syncJIT()
            self.syncAOT()
            self.appendLog(self.jitDetail, level: self.jitAvailable ? .info : .warn)
            self.appendLog("AOT 单元 \(self.aot.translatedCount) 个 · 共 \(self.aot.totalBlocks) 块",
                           level: .info)
        }
    }

    /// Start the guest Android system. On stock iOS this is AOT-only; on a
    /// jailbroken or JIT-granted host it negotiates AOT+JIT automatically.
    func start() {
        guard phase != .booting else { return }
        phase = .booting
        failureMessage = nil
        bootSteps = GuestBoot.Stage.allCases.map {
            GuestBoot.Step(stage: $0, detail: "", state: .pending)
        }

        let handle = GraftFFI.makeEngine(aotUnits: Int32(aot.translatedCount),
                                         jitAvailable: jit.available)
        engineHandle = handle

        let mode = GraftFFI.negotiate(handle, jitAvailable: jit.available)
        modeLabel = mode.label
        aotBlocks = GraftFFI.aotBlocks(handle)
        let caps = GraftFFI.capabilities(handle)
        capabilityBits = caps
        appendLog("执行模式 \(mode.label) · AOT \(aotBlocks) 块", level: .info)

        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            let error = GuestBoot.boot(capabilities: caps) { step in
                DispatchQueue.main.async { self?.apply(step) }
            }
            DispatchQueue.main.async {
                guard let self else { return }
                if let error {
                    self.phase = .failed
                    self.failureMessage = error.localizedDescription
                    self.appendLog("启动失败：\(error.localizedDescription)", level: .error)
                } else {
                    self.phase = .running
                    self.appendLog("客体桌面已就绪", level: .info)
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
        failureMessage = nil
        bootSteps = GuestBoot.Stage.allCases.map {
            GuestBoot.Step(stage: $0, detail: "", state: .pending)
        }
        appendLog("运行时已停止", level: .info)
    }

    // MARK: - Capabilities

    /// Re-run the JIT probe (real `movz w0,#42` self-check) and mirror it.
    func probeJIT() {
        jit.probe()
        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            self.syncJIT()
            self.appendLog("JIT 探测：\(self.jitDetail)", level: self.jitAvailable ? .info : .warn)
        }
    }

    private func syncJIT() {
        jitAvailable = jit.available
        jitSourceLabel = jit.source.label
        jitDetail = jit.detail
        jitSelfCheckPassed = jit.selfCheckPassed
    }

    private func syncAOT() {
        aotUnits = aot.units
    }

    private func refreshGraphicsChain() {
        let chain = GraphicsResolver.resolve(requested: vulkanBackend, device: gpuClass)
        vulkanBackend = chain.effective
        graphicsChain = chain.shortDescription
    }

    // MARK: - Guest image

    func refreshImage() {
        imageInfo = GuestBoot.currentImage()
        guard let info = imageInfo else {
            appendLog("未找到 system.erofs", level: .warn)
            return
        }
        appendLog("系统镜像：\(info.source.rawValue) · \(info.sizeDescription)"
                  + (info.isValid ? "" : " · 校验失败"),
                  level: info.isValid ? .info : .error)
        if let probe = info.probe {
            if let error = probe.error {
                appendLog("镜像读取失败：\(error)", level: .error)
            } else {
                appendLog("镜像内容：根目录 \(probe.rootEntries) 项 · init "
                          + (probe.hasInit ? "已找到（\(probe.initLayout)）" : "缺失")
                          + " · libc.so " + (probe.hasLibc ? "已找到" : "缺失"),
                          level: probe.hasInit ? .info : .warn)
            }
        }
    }

    func importImage(from url: URL) {
        let scoped = url.startAccessingSecurityScopedResource()
        defer { if scoped { url.stopAccessingSecurityScopedResource() } }
        do {
            try GuestBoot.installImage(from: url)
            appendLog("已导入镜像：\(url.lastPathComponent)", level: .info)
        } catch {
            appendLog("导入镜像失败：\(error.localizedDescription)", level: .error)
        }
        refreshImage()
    }

    func restoreBundledImage() {
        do {
            try GuestBoot.removeImageOverride()
            appendLog("已恢复 IPA 内置镜像", level: .info)
        } catch {
            appendLog("恢复内置镜像失败：\(error.localizedDescription)", level: .error)
        }
        refreshImage()
    }

    // MARK: - Self-test

    /// Execute the bundled AArch64 fixture through the block interpreter and
    /// measure how much of it can run as native passthrough. This is the real
    /// "does the engine work on this device" check, not an assumed one.
    func runSelfTest() {
        guard let url = Bundle.main.url(forResource: "hello", withExtension: "elf"),
              let data = try? Data(contentsOf: url) else {
            appendLog("自检失败：缺少内置 hello.elf", level: .error)
            return
        }
        let bytes = [UInt8](data)
        let result = GraftFFI.runELFBlock(bytes)
        let coverage = GraftFFI.jitCoverage(bytes, maxWords: 64)
        selfTest = SelfTestResult(output: result.output,
                                  exitCode: result.exitCode,
                                  errorCode: result.errorCode,
                                  blockHits: result.blockHits,
                                  blockMisses: result.blockMisses,
                                  coverage: coverage)
        appendLog("自检：exit=\(result.exitCode) 输出=\(result.output.trimmingCharacters(in: .whitespacesAndNewlines))"
                  + " 块命中=\(result.blockHits)/\(result.blockMisses)",
                  level: result.succeeded ? .info : .error)
    }

    // MARK: - Input

    func handleTouches(_ events: [GuestTouch]) {
        touchBridge.dispatch(events)
        activeTouches = touchBridge.activeFingers
    }

    func handleDisplayRefreshRate(_ hz: Double) {
        displayRefreshRate = hz
    }

    // MARK: - Boot steps

    private func apply(_ step: GuestBoot.Step) {
        guard let index = bootSteps.firstIndex(where: { $0.stage == step.stage }) else { return }
        bootSteps[index] = step
        switch step.state {
        case .failed: appendLog("\(step.title)：\(step.detail)", level: .error)
        case .done:   appendLog("\(step.title)：\(step.detail)", level: .info)
        case .active, .pending: break
        }
    }

    // MARK: - Log

    func appendLog(_ message: String, level: LogEntry.Level = .info) {
        log.append(LogEntry(date: Date(), level: level, message: message))
        if log.count > 500 { log.removeFirst(log.count - 500) }
    }

    func clearLog() { log.removeAll() }

    deinit {
        if let handle = engineHandle { GraftFFI.freeEngine(handle) }
    }
}
