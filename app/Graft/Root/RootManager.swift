import Foundation
import Combine

/// Guest `root` (KernelSU-style) management inside the Android environment.
///
/// Root here is scoped to the guest — it grants superuser to apps *inside*
/// Graft and never touches the host iOS system. Like the twoyi roadmap, a full
/// build can expose a KernelSU-compatible API so existing modules work.
final class RootManager: ObservableObject {

    @Published private(set) var enabled = false
    @Published private(set) var grantedApps: [String] = []

    /// Whether guest root is enabled (a build-time/runtime toggle).
    func configure(enabled: Bool) {
        self.enabled = enabled
    }

    /// Grant or revoke superuser to a guest package.
    func setGrant(package: String, granted: Bool) {
        if granted, !grantedApps.contains(package) {
            grantedApps.append(package)
        } else if !granted {
            grantedApps.removeAll { $0 == package }
        }
        // Full build: persist to guest /data/adb/modules + su daemon policy.
    }

    func isGranted(_ package: String) -> Bool {
        grantedApps.contains(package)
    }
}
