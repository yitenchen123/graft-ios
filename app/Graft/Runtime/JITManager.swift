import Foundation
import Combine

/// JIT capability detection and entitlement acquisition.
///
/// Three authorization paths, mirroring Henge/Husk across the two target
/// devices and the iOS versions in between:
/// - Jailbroken (iPhone X / iOS 16.7): the app is unsandboxed, so
///   `mmap(PROT_EXEC)` works directly. No debugger needed.
/// - Debugger bless (iOS 17–26, incl. 17 Pro Max / 26.3 TXM): runtime codegen
///   needs an attached debugger — StikDebug / TrollStore / SideStore JIT.
/// - On-device pairing (iOS 27): the built-in StikJIT helper pairs on-device,
///   no computer required.
///
/// Graft never *assumes* JIT works: it runs a real self-check (write
/// `movz w0,#42; ret` into an RX page and call it). JIT is an optimization —
/// when unavailable the block interpreter and AOT baseline still run Android.
final class JITManager: ObservableObject {

    enum Source: String {
        case jailbroken      = "越狱无沙盒"
        case debugger        = "调试器授权"
        case onDevicePairing = "iOS 27 设备自配对"
        case none            = "不可用"

        var authCode: GraftFFI.JitAuthCode {
            switch self {
            case .jailbroken:      return .jailbreak
            case .debugger:        return .debuggerBless
            case .onDevicePairing: return .onDevicePairing
            case .none:            return .unavailable
            }
        }

        var label: String { GraftFFI.jitAuthLabel(authCode) }
    }

    @Published private(set) var available = false
    @Published private(set) var source: Source = .none
    @Published private(set) var detail = ""
    /// True only when the real `movz w0,#42` self-check returned 42.
    @Published private(set) var selfCheckPassed = false

    /// Probe JIT: pick the likely authorization path, then verify with the
    /// real Rust self-check. The path tells us *why* JIT may work; the
    /// self-check proves whether it *actually* does right now.
    func probe() {
        let expectedPath = Self.detectPath()
        let check = GraftFFI.jitSelfCheck()
        let pathWorks = GraftFFI.jitAuthGrants(expectedPath.authCode)

        // The Rust self-check executes natively only on aarch64; on stock iOS
        // before a debugger attaches it reports unavailable. Fall back to the
        // authorization path + the Swift mprotect probe in that case.
        let swiftProbe = check.executedNatively ? check.works : Self.canExecuteRuntimeCode()
        let ok = swiftProbe && pathWorks

        DispatchQueue.main.async {
            self.selfCheckPassed = check.works
            self.available = ok
            self.source = ok ? expectedPath : .none
            self.detail = self.describe(ok: ok, path: expectedPath, check: check)
        }
    }

    /// Attempt to acquire JIT. Jailbroken / iOS 27 devices self-acquire;
    /// iOS 17–26 need an external debugger attach, for which we surface guidance.
    func acquire() {
        switch Self.detectPath() {
        case .jailbroken, .onDevicePairing:
            probe()
        case .debugger:
            DispatchQueue.main.async {
                self.detail = "请在电脑端用 StikDebug / TrollStore 附加调试以授予 JIT，" +
                              "或将设备升级到 iOS 27 使用内置 StikJIT 自配对；也可直接以纯 AOT 模式运行"
            }
        case .none:
            probe()
        }
    }

    private func describe(ok: Bool, path: Source, check: GraftFFI.JitSelfCheck) -> String {
        if ok {
            let proof = check.works ? "（movz w0,#42 自检通过）" : ""
            return "已授权：\(path.label) — 启用 AOT+JIT 混合\(proof)"
        }
        return "运行时代码生成受限，回退到块解释器/AOT（不影响安装与运行）"
    }

    // MARK: - Path detection

    /// Choose the most capable authorization path for this device.
    static func detectPath() -> Source {
        if isJailbroken() { return .jailbroken }
        if #available(iOS 27, *) { return .onDevicePairing }
        // iOS 17–26 (TXM on 26+): debugger required.
        if #available(iOS 17, *) { return .debugger }
        return .none
    }

    static func isJailbroken() -> Bool {
        let paths = [
            "/bin/bash", "/usr/bin/ssh", "/var/lib/dpkg/status",
            "/Applications/Cydia.app", "/Library/MobileSubstrate/MobileSubstrate.dylib"
        ]
        return paths.contains { FileManager.default.fileExists(atPath: $0) }
    }

    /// Swift-side fallback probe: map a page, write, flip to RX. AMFI blocks
    /// this on stock iOS without a JIT grant. The Rust self-check is authoritative
    /// where it can execute natively; this covers iOS builds where it cannot.
    static func canExecuteRuntimeCode() -> Bool {
        let size = Int(getpagesize())
        let ptr = mmap(nil, size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0)
        guard let ptr, ptr != MAP_FAILED else { return false }
        defer { munmap(ptr, size) }
        memset(ptr, 0x90, size)
        return mprotect(ptr, size, PROT_READ | PROT_EXEC) == 0
    }
}
