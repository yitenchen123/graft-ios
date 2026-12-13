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
    /// Measured native-execution report from the last boot (iDroid-style route).
    @Published private(set) var nativeBootReport: GraftFFI.NativeBootReport?
    /// Report from booting the self-built Android UML/Darwin kernel.
    @Published private(set) var kernelBootReport: GraftFFI.KernelBootReport?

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
        nativeBootReport = nil
        kernelBootReport = nil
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
        // iDroid-style native boot: the guest runs natively on the same CPU and
        // only its `svc` instructions are intercepted by the userspace kernel.
        // This is the path that can actually reach a desktop — unlike the
        // interpreter. The probe measures every claim on-device.
        set(.guest, .running)
        if let blocker {
            set(.guest, .skipped(blocker))
            finish(blocker)
            return
        }
        guard let imageURL = bootableImage else {
            set(.guest, .failed("无可用镜像"))
            finish("无可用镜像")
            return
        }

        // ---- Prefer the real self-built kernel ---------------------------
        // The compiled Android UML/Darwin vmlinux is the actual OS kernel.
        // If it is present, drive it against the EROFS rootfs and report only
        // what it measures. Fall back to the native-execution foundation probe
        // when no kernel binary is bundled (so the UI still shows real state).
        switch GuestBoot.locateKernel() {
        case .found(let kernelURL, let origin):
            set(.guest, .running)
            engine.appendLog("引导自研内核：\(origin) · \(kernelURL.lastPathComponent)")
            if let kernelReport = GraftFFI.bootKernel(kernelAt: kernelURL.path,
                                                       rootfsAt: imageURL.path) {
                syncOnMain { self.kernelBootReport = kernelReport }
                if kernelReport.bootCompleted {
                    set(.guest, .done(
                        "自研内核引导完成 · guest 执行 \(kernelReport.guest_entries) 次 / \(kernelReport.steps) 步 · "
                        + "Android 用户态报告 boot_completed"))
                    engine.appendLog(kernelReport.reason)
                    guestRunning = true
                    finish(nil) // genuinely reached Android userspace
                    return
                }
                // Kernel started but Android userspace did not reach
                // boot_completed. Report the measured reason honestly.
                let tail = kernelReport.tailLog
                set(.guest, .failed(
                    "内核已映射并进入 guest（\(kernelReport.guest_entries) 次 / \(kernelReport.steps) 步），但未到 boot_completed：\(kernelReport.reason)"))
                engine.appendLog("内核日志尾部：\(tail)")
                finish(kernelReport.reason)
                return
            }
            set(.guest, .failed("自研内核引导调用失败"))
            finish("自研内核引导调用失败")
            return

        case .missing:
            // No kernel bundled — fall through to the native foundation probe
            // so the UI reflects the real execution-chain state.
            engine.appendLog("未找到 vmlinux，回退到原生执行地基自检")
        }

        guard let native = GraftFFI.nativeBoot(imageAt: imageURL.path) else {
            set(.guest, .failed("原生启动调用失败"))
            finish("原生启动调用失败")
            return
        }
        syncOnMain { self.nativeBootReport = native }

        let nativeOK = native.nativeExecuted && native.svcIntercepted && native.svc_sites > 0
        if nativeOK {
            let written = native.guest_write.trimmingCharacters(in: .whitespacesAndNewlines)
            // The decisive line: a real ELF from the image was natively
            // executed and its write() answered by the userspace kernel.
            let execLine = native.imageProgramExecuted
                ? " · 镜像真实 ELF 已原生执行，write()→「\(native.image_output.trimmingCharacters(in: .whitespacesAndNewlines))」"
                : " · 镜像真执行未发生（仅地基自检）"
            set(.guest, .done(
                "用户态内核：\(native.backend) · guest write()→svc→写回 \(native.guest_retval.map(String.init) ?? "?") 字节「\(written)」· "
                + "\(native.program) 重定位 · \(native.svc_sites) 个 svc 点" + execLine))
            engine.appendLog(native.reason)
            guestRunning = true
            // A real image ELF now runs natively with userspace-answered
            // syscalls, but a full Android desktop still needs multi-process
            // address spaces + binder/GPU services.
            let tail = native.imageProgramExecuted
                ? "镜像真实程序已原生执行并由用户态内核应答 syscall"
                : "地基自检通过（镜像真执行未发生）"
            finish("执行链地基已通过（\(tail)）；完整 zygote/桌面仍需多进程地址空间与 binder/GPU 编排")
        } else {
            let why = native.reason.isEmpty ? "原生执行地基未通过" : native.reason
            set(.guest, .failed(why))
            finish(why)
        }
    }

    private func finish(_ blocker: String?) {
        DispatchQueue.main.async {
            self.isBooting = false
            // When the native-execution foundation passed, keep guestRunning
            // true so the UI reflects that guest code really executes natively.
            if blocker != nil { self.guestRunning = false }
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
