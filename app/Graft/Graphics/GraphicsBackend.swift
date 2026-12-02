import Foundation

#if canImport(Darwin)
import Darwin
#endif

/// The Vulkan driver that lowers guest Vulkan commands to Metal.
///
/// IMPORTANT: both choices end in Metal — the guest never speaks Metal
/// directly (Android emits Vulkan/GLES, iOS only understands Metal). The
/// switch selects *which driver* performs the translation, not whether Metal
/// is used at all.
enum VulkanBackend: String, CaseIterable, Identifiable {
    case kosmicKrisp = "KosmicKrisp"
    case moltenVK = "MoltenVK"

    var id: String { rawValue }

    /// KosmicKrisp is the Mesa Vulkan driver built on Metal 4 (A14+ and iOS 26+).
    var requiresMetal4: Bool { self == .kosmicKrisp }

    var summary: String {
        switch self {
        case .kosmicKrisp:
            return "完整 Vulkan 1.4 · SPIR-V→NIR→MSL · 需 Metal 4（A14+ / iOS 26+）"
        case .moltenVK:
            return "Vulkan 可移植子集 · SPIRV-Cross→MSL · A11 起可用"
        }
    }
}

/// Host GPU class derived from the hardware model identifier.
enum DeviceGPUClass: String {
    case metal4 = "Metal 4 (A14+ / M 系列)"
    case legacy = "Metal 3 及以下 (A11–A13 / 旧 iPad)"
    case unknown = "未知芯片"

    var supportsKosmicKrisp: Bool { self == .metal4 }
}

/// OpenGL / OpenGL ES front-end. Mirrors Andarium's Mesa stack exactly:
/// guest Mesa Virgl + Zink turns GL into Vulkan on every device; only the
/// Vulkan tail (KosmicKrisp vs MoltenVK) is device-dependent.
enum GLESBackend {
    static let name = "Mesa Virgl + Zink"
    static let versions = "OpenGL 4.6 / GLES 3.2"
}

/// Resolved graphics configuration for the current device + user choice.
struct GraphicsChain {
    let deviceClass: DeviceGPUClass
    let requested: VulkanBackend
    let effective: VulkanBackend
    let glesChain: String
    let vulkanChain: String

    /// True when the requested backend was not available on this device.
    var wasDowngraded: Bool { requested != effective }

    var description: String {
        let note = wasDowngraded ? " · 已按设备能力回退" : ""
        return "GPU \(deviceClass.rawValue) · 后端 \(effective.rawValue)\(note)\n\(glesChain)\n\(vulkanChain)"
    }
}

/// Pure logic: device detection + capability negotiation. Kept free of
/// ObservableObject so nesting inside RuntimeEngine cannot break SwiftUI
/// observation (avoids the nested-ObservableObject refresh pitfall).
enum GraphicsResolver {
    private static let defaultsKey = "graft.vulkan.backend"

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
        // Metal 4 is a iOS 26+ API. An A14 device still on iOS 16–25 has the
        // silicon but not the Metal 4 runtime, so KosmicKrisp cannot load.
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

    /// Resolve a user request against real device capability. An A11–A13
    /// device that requests KosmicKrisp silently falls back to MoltenVK.
    static func resolve(requested: VulkanBackend, device: DeviceGPUClass) -> GraphicsChain {
        let effective: VulkanBackend = (requested.requiresMetal4 && !device.supportsKosmicKrisp)
            ? .moltenVK
            : requested
        let gles = "\(GLESBackend.versions) → \(GLESBackend.name) → \(effective.rawValue) → Metal"
        let vk = "Vulkan → \(effective.rawValue) → Metal"
        return GraphicsChain(
            deviceClass: device,
            requested: requested,
            effective: effective,
            glesChain: gles,
            vulkanChain: vk
        )
    }

    /// Restore the persisted choice, defaulting by device class on first run.
    static func restoredPreference(device: DeviceGPUClass) -> VulkanBackend {
        if let saved = UserDefaults.standard.string(forKey: defaultsKey),
           let backend = VulkanBackend(rawValue: saved) {
            return backend
        }
        return device.supportsKosmicKrisp ? .kosmicKrisp : .moltenVK
    }

    static func persist(_ backend: VulkanBackend) {
        UserDefaults.standard.set(backend.rawValue, forKey: defaultsKey)
    }
}
