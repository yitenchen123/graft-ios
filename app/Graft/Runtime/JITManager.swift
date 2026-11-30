import Foundation
import Combine

/// JIT capability detection and entitlement acquisition.
///
/// Two paths, matching the two target devices:
/// - Jailbroken (iPhone X / iOS 16.7): the app is unsandboxed, so
///   `mmap(PROT_EXEC)` works directly. No debugger needed.
/// - Stock iOS (17 Pro Max / iOS 26.3): runtime codegen needs `get-task-allow`.
///   Granted by attaching a debug server (StikDebug / SideStore JIT) or by
///   an enterprise/debug signed build that carries the entitlement.
///
/// When JIT is unavailable, Graft still works — it just runs in AOT-only mode
/// using the build-time translated units. JIT is an optimization, not a
/// requirement.
final class JITManager: ObservableObject {

    enum Source: String {
        case jailbroken = "越狱无沙盒"
        case debugger   = "调试器授权"
        case entitlement = "签名 entitlements"
        case none       = "不可用"
    }

    @Published private(set) var available = false
    @Published private(set) var source: Source = .none
    @Published private(set) var detail = ""

    /// Probe whether this process can create executable memory.
    /// This is a real capability check: it allocates a page, tries to make it
    /// executable, and immediately releases it. Stock iOS without JIT refuses.
    func probe() {
        let ok = Self.canExecuteRuntimeCode()
        DispatchQueue.main.async {
            self.available = ok
            self.source = ok ? (Self.isJailbroken() ? .jailbroken : .entitlement) : .none
            self.detail = ok
                ? "运行时代码生成可用，将启用 AOT+JIT 混合模式"
                : "运行时代码生成受限，回退到纯 AOT 模式（不影响安装与运行）"
        }
    }

    /// Attempt to acquire JIT via a local debug server on jailbroken devices.
    /// On stock iOS this must be granted externally; we surface guidance.
    func acquire() {
        if Self.isJailbroken() {
            probe()
        } else {
            DispatchQueue.main.async {
                self.detail = "请在电脑端用 StikDebug / SideStore 附加调试以授予 JIT，或直接以纯 AOT 模式运行"
            }
        }
    }

    // MARK: - Low-level capability checks

    static func isJailbroken() -> Bool {
        let paths = [
            "/bin/bash", "/usr/bin/ssh", "/var/lib/dpkg/status",
            "/Applications/Cydia.app", "/Library/MobileSubstrate/MobileSubstrate.dylib"
        ]
        return paths.contains { FileManager.default.fileExists(atPath: $0) }
    }

    /// Try to map a page and mark it executable. Returns true if W^X permits
    /// runtime codegen in this process.
    static func canExecuteRuntimeCode() -> Bool {
        let size = Int(getpagesize())
        let ptr = mmap(nil, size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0)
        guard let ptr, ptr != MAP_FAILED else { return false }
        defer { munmap(ptr, size) }
        // Writing then flipping to RX is what AMFI blocks on stock iOS.
        memset(ptr, 0x90, size)
        return mprotect(ptr, size, PROT_READ | PROT_EXEC) == 0
    }
}
