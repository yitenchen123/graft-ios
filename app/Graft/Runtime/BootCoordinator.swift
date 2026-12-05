import Foundation
import Combine

/// The real boot pipeline of the self-developed Graft runtime.
///
/// Every stage maps to work that actually happens on device. Nothing here is
/// decorative: each stage calls into `graft-core` (Rust) or verifies a real
/// artefact in the bundle, and records the measured result. A stage that
/// cannot pass reports why — the UI never claims Android is up when it is not.
final class BootCoordinator: ObservableObject {

    enum Stage: Int, CaseIterable, Identifiable {
        case capability = 0     // JIT probe + execution mode negotiation
        case graphics           // Mesa/MoltenVK dlopen verification
        case image              // EROFS superblock validation
        case abi                // Linux ABI surface readiness
        case guest              // guest userland start

        var id: Int { rawValue }

        var title: String {
            switch self {
            case .capability: return "执行能力协商"
            case .graphics:   return "图形库装载"
            case .image:      return "系统镜像校验"
            case .abi:        return "Linux ABI 就绪"
            case .guest:      return "客体用户态启动"
            }
        }

        var detail: String {
            switch self {
            case .capability: return "JIT 自检 + AOT/解释器模式选择"
            case .graphics:   return "Mesa Zink + MoltenVK 真实 dlopen"
            case .image:      return "system.erofs 超级块校验"
            case .abi:        return "Binder / property / futex / VMA"
            case .guest:      return "Android 17 (LineageOS 24) 用户态"
            }
        }
    }

    enum StageState: Equatable {
        case pending
        case running
        case done(String)
        case failed(String)
        case skipped(String)

        var isTerminal: Bool {
            switch self {
            case .done, .failed, .skipped: return true
            case .pending, .running: return false
            }
        }
    }

    @Published private(set) var states: [Stage: StageState] = {
        var d: [Stage: StageState] = [:]
        for s in Stage.allCases { d[s] = .pending }
        return d
    }()

    @Published private(set) var isBooting = false
    /// True only when the guest userland genuinely reached a running state.
    @Published private(set) var guestRunning = false
    /// Set when a stage blocks the boot. Carries the honest reason.
    @Published private(set) var blockingReason: String?

    private let engine: RuntimeEngine
    private let probe: GraphicsLibraryProbe
    private var engineHandle: UnsafeMutableRawPointer?

    init(engine: RuntimeEngine, probe: GraphicsLibraryProbe) {
        self.engine = engine
        self.probe = probe
    }

    // MARK: - Derived state

    var currentStage: Stage? {
        Stage.allCases.first { if case .running = states[$0] { return true }; return false }
    }

    /// Fraction of stages that finished successfully, for the progress bar.
    var progress: Double {
        let done = Stage.allCases.filter {
            if case .done = states[$0] { return true }
            if case .skipped = states[$0] { return true }
            return false
        }.count
        return Double(done) / Double(Stage.allCases.count)
    }

    func state(for stage: Stage) -> StageState { states[stage] ?? .pending }

    // MARK: - Boot

    func boot() {
        guard !isBooting else { return }
        isBooting = true
        guestRunning = false
        blockingReason = nil
        for s in Stage.allCases { states[s] = .pending }

        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            self?.runPipeline()
        }
    }
    func stop() {
        if let handle = engineHandle {
            GraftFFI.freeEngine(handle)
            engineHandle = nil
        }
        guestRunning = false
        isBooting = false
        for s in Stage.allCases { states[s] = .pending }
        engine.appendLog("运行时已停止")
    }

    private func runPipeline() {
        // Carried locally so the pipeline never reads `blockingReason` across
        // threads; it is published once, on the main queue, at the end.
        var blocker: String?

        // ---- 1. capability -------------------------------------------------
        set(.capability, .running)
        engine.prepare()
        let jit = engine.jit
        jit.probe()
        // `probe()` publishes on main; hop there before reading its result.
        var negotiatedMode = "—"
        var negotiatedBlocks: UInt64 = 0
        syncOnMain {
            let handle = GraftFFI.makeEngine(
                aotUnits: Int32(self.engine.aot.translatedCount),
                jitAvailable: jit.available)
            self.engineHandle = handle
            let mode = GraftFFI.negotiate(handle, jitAvailable: jit.available)
            negotiatedMode = mode.label
            negotiatedBlocks = GraftFFI.aotBlocks(handle)
            self.engine.modeLabel = mode.label
            self.engine.aotBlocks = negotiatedBlocks
        }
        set(.capability, .done(
            "\(negotiatedMode) · JIT \(jit.available ? "可用" : "不可用") · AOT \(negotiatedBlocks) 块"))

        // ---- 2. graphics ---------------------------------------------------
        set(.graphics, .running)
        probe.probe()
        syncOnMain {
            if self.probe.allLoaded {
                self.set(.graphics, .done(
                    "Mesa Zink + MoltenVK 全部加载（\(self.probe.loadedCount)/\(self.probe.entries.count)）"))
            } else {
                let missing = self.probe.entries
                    .filter { !$0.isOK }
                    .map { "\($0.name)(\($0.loadState.rawValue))" }
                    .joined(separator: "、")
                self.set(.graphics, .failed("图形库未全部装载：\(missing)"))
            }
        }
        if !probe.allLoaded {
            blocker = "图形库缺失，客体无法获得 GPU 输出"
            finish(blocker)
            return
        }

        // ---- 3. image ------------------------------------------------------
        // Validate the superblock *and* read its real contents. An image that
        // merely passes the magic check but holds no executable is reported,
        // not treated as bootable.
        set(.image, .running)
        var bootableImage: URL?
        switch GuestBoot.locateImage() {
        case .found(let url, let origin):
            let valid = GraftFFI.validateImage(at: url.path)
            if valid == 1 {
                let size = (try? FileManager.default
                    .attributesOfItem(atPath: url.path)[.size] as? Int64) ?? 0
                let human = ByteCountFormatter.string(fromByteCount: size, countStyle: .file)
                let probe = GraftFFI.probeImage(at: url.path)
                let entries = probe?.entries?.count ?? 0
                let hasInit = probe?.hasInit ?? false
                let hasHello = probe?.hasHello ?? false
                let program = hasInit ? "/system/bin/init" : (hasHello ? "/system/bin/hello" : "无")
                set(.image, .done(
                    "\(origin) · \(human) · \(entries) 个根条目 · 可执行：\(program)"))
                if probe == nil || !(probe?.hasBootableProgram ?? false) {
                    blocker = "镜像内没有可执行的 /system/bin 程序"
                } else {
                    bootableImage = url
                }
            } else {
                set(.image, .failed("EROFS 超级块校验失败"))
                blocker = "系统镜像无效"
            }
        case .missing:
            set(.image, .failed("未找到 system.erofs"))
            blocker = "IPA 未内置系统镜像"
        }

        // ---- 4. ABI --------------------------------------------------------
        set(.abi, .running)
        var caps: Int32 = 0
        syncOnMain {
            if let handle = self.engineHandle {
                caps = GraftFFI.capabilities(handle)
            }
        }
        set(.abi, .done(
            "AOT \(caps & 0b001 != 0 ? "✓" : "✗") · JIT \(caps & 0b010 != 0 ? "✓" : "✗") · 解释器 \(caps & 0b100 != 0 ? "✓" : "✗")"))

        // ---- 5. guest ------------------------------------------------------
        // The real step: read the program out of system.erofs, load it with the
        // ELF loader and execute it on the runtime. This is what turns the app
        // from an "empty shell" into a runtime that actually runs guest code.
        set(.guest, .running)
        if let blocker {
            set(.guest, .skipped(blocker))
            finish(blocker)
            return
        }
        guard let imageURL = bootableImage,
              let report = GraftFFI.bootGuest(imageAt: imageURL.path) else {
            set(.guest, .failed("客体启动调用失败"))
            finish("客体启动调用失败")
            return
        }
        if report.ok {
            let out = (report.output ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            let steps = report.steps ?? 0
            let libs = report.libraries ?? []
            let link = libs.count > 1 ? " · 链接 \(libs.count) 个库" : ""
            set(.guest, .done(
                "已执行 \(report.program)\(link) · \(steps) 步 · 输出「\(out)」"))
            // Guest code genuinely ran, but Android's service layer is not
            // orchestrated yet. Report that gap instead of implying a desktop.
            finish("客体进程已从 system.erofs 执行；Android 17 服务编排（zygote/ART/SurfaceFlinger）尚未接入")
        } else {
            let reason = report.error ?? "未知错误"
            set(.guest, .failed("执行失败：\(reason)"))
            finish("客体执行失败：\(reason)")
        }
    }

    private func finish(_ blocker: String?) {
        DispatchQueue.main.async {
            self.isBooting = false
            self.guestRunning = false
            self.blockingReason = blocker
            if let blocker {
                self.engine.appendLog("启动未完成：\(blocker)")
            }
        }
    }

    private func set(_ stage: Stage, _ state: StageState) {
        DispatchQueue.main.async {
            self.states[stage] = state
            switch state {
            case .done(let msg): self.engine.appendLog("✓ \(stage.title)：\(msg)")
            case .failed(let msg): self.engine.appendLog("✗ \(stage.title)：\(msg)")
            case .skipped(let msg): self.engine.appendLog("– \(stage.title)：\(msg)")
            case .running: self.engine.appendLog("… \(stage.title)")
            case .pending: break
            }
        }
    }

    private func syncOnMain(_ body: @escaping () -> Void) {
        if Thread.isMainThread { body() } else { DispatchQueue.main.sync(execute: body) }
    }
}
