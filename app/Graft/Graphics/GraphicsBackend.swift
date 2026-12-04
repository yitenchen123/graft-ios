import Foundation

#if canImport(Darwin)
import Darwin
#endif

/// The Vulkan driver that lowers guest Vulkan commands to Metal.
///
/// Graft is MoltenVK-only (locked decision, docs/ROADMAP.md). MoltenVK maps
/// Vulkan to Metal 2/3 and therefore covers the whole target range — iPhone X
/// (A11 / iOS 16) through 17 Pro Max (A19 / iOS 26). Drivers requiring Metal 4
/// are deliberately not used: Metal 4 starts at A14 / iOS 26, so they cannot
/// serve the A11 target.
enum VulkanBackend: String, CaseIterable, Identifiable {
    case moltenVK = "MoltenVK"

    var id: String { rawValue }

    var summary: String {
        "Vulkan 可移植子集 · SPIRV-Cross→MSL · Metal 2 起 · A11/iOS 16 可用"
    }
}

/// Host GPU class derived from the hardware model identifier.
enum DeviceGPUClass: String {
    case metal4 = "Metal 4 (A14+ / M 系列)"
    case legacy = "Metal 3 及以下 (A11–A13 / 旧 iPad)"
    case unknown = "未知芯片"

    /// Compact chip label for the hero row.
    var shortLabel: String {
        switch self {
        case .metal4: return "Metal 4"
        case .legacy: return "Metal 2/3"
        case .unknown: return "GPU 未知"
        }
    }
}

/// OpenGL / OpenGL ES front-end. Mesa Virgl + Zink turns GL into Vulkan on
/// every device; only the Vulkan tail is device-dependent, and Graft pins it
/// to MoltenVK so A11 / iOS 16 stays covered.
enum GLESBackend {
    static let name = "Mesa Virgl + Zink"
    static let versions = "OpenGL 4.6 / GLES 3.2"
}

/// Resolved graphics configuration for the current device.
///
/// There is exactly one Vulkan driver (MoltenVK), so this carries no
/// negotiation state — only the measured device class plus the two chains,
/// rendered for display.
struct GraphicsChain {
    let deviceClass: DeviceGPUClass
    let vulkan: VulkanBackend
    let glesChain: String
    let vulkanChain: String

    var description: String {
        "GPU \(deviceClass.rawValue) · 后端 \(vulkan.rawValue)\n\(glesChain)\n\(vulkanChain)"
    }
}

/// Pure logic: device detection + capability negotiation. Kept free of
/// ObservableObject so nesting inside RuntimeEngine cannot break SwiftUI
/// observation (avoids the nested-ObservableObject refresh pitfall).
enum GraphicsResolver {
    /// Raw `hw.machine` identifier, e.g. "iPhone10,3" (iPhone X / A11).
    static func hardwareModel() -> String {
        #if canImport(Darwin)
        var size = 0
        sysctlbyname("hw.machine", nil, &size, nil, 0)
        guard size > 0 else { return "unknown" }
        var buffer = [CChar](repeating: 0, count: size)
        sysctlbyname("hw.machine", &buffer, &size, nil, 0)
        return String(cString: buffer)
        #else
        return "unknown"
        #endif
    }

    /// Read `hw.machine` (e.g. "iPhone10,3" = iPhone X / A11,
    /// "iPad13,1" = iPad Air 4 / A14, "Mac15,3" = Apple silicon).
    static func detectDeviceClass(modelOverride: String? = nil) -> DeviceGPUClass {
        let model: String?
        #if canImport(Darwin)
        if let override = modelOverride {
            model = override
        } else {
            var size = 0
            sysctlbyname("hw.machine", nil, &size, nil, 0)
            var buffer = [CChar](repeating: 0, count: max(size, 1))
            sysctlbyname("hw.machine", &buffer, &size, nil, 0)
            model = String(cString: buffer)
        }
        #else
        model = modelOverride
        #endif
        guard let model else { return .unknown }
        let hardware = classify(model)
        // Metal 4 is an iOS 26+ API. An A14 device still on iOS 16–25 has the
        // silicon but not the Metal 4 runtime.
        if hardware == .metal4 && systemMajorVersion() < 26 {
            return .legacy
        }
        return hardware
    }

    /// Major OS version via ProcessInfo — numeric so deployment target 16.0
    /// compiles without referencing an iOS 26 SDK availability symbol.
    private static func systemMajorVersion() -> Int {
        ProcessInfo.processInfo.operatingSystemVersion.majorVersion
    }

    /// Map `hw.machine` to a Metal 4 capable hardware class.
    ///
    /// Metal 4 needs A14 or Apple silicon (M series). Model-major cutoffs:
    ///   iPhone13,x  = iPhone 12 / A14   -> first Metal 4 iPhone
    ///   iPad13,x    = iPad Air 4 / A14  -> first Metal 4 iPad
    ///   Mac13,x+    = Apple silicon (Designed-for-iPad runs only on M series)
    /// Everything older (incl. iPhone10,x A11 on iPhone X) stays on Metal 3.
    static func classify(_ model: String) -> DeviceGPUClass {
        let lower = model.lowercased()

        // Apple silicon Mac ("Designed for iPad"). iOS apps only run on M
        // series Macs here, all of which support Metal 4.
        if lower.hasPrefix("mac") { return .metal4 }

        let prefix: String
        if lower.hasPrefix("iphone") {
            prefix = "iphone"
        } else if lower.hasPrefix("ipad") {
            prefix = "ipad"
        } else {
            // iPod touch and anything unknown -> conservative (no Metal 4).
            return lower.hasPrefix("ipod") ? .legacy : .unknown
        }

        let tail = lower.dropFirst(prefix.count)
        let majorText = tail.split(separator: ",").first.map(String.init) ?? ""
        guard let major = Int(majorText) else { return .unknown }

        // iPhone 12 (13,x) and iPad Air 4 (13,x) are the first A14 devices.
        return major >= 13 ? .metal4 : .legacy
    }

    /// Build the chain for this device. Graft is MoltenVK-only, so the driver
    /// never varies; the device class is carried through for display only.
    static func resolve(device: DeviceGPUClass) -> GraphicsChain {
        let vulkan: VulkanBackend = .moltenVK
        return GraphicsChain(
            deviceClass: device,
            vulkan: vulkan,
            glesChain: "\(GLESBackend.versions) → \(GLESBackend.name) → \(vulkan.rawValue) → Metal",
            vulkanChain: "Vulkan → \(vulkan.rawValue) → Metal"
        )
    }
}
