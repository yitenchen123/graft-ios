//! M4 graphics: device capability → Vulkan/GLES backend negotiation.
//!
//! Guest Android emits Vulkan / GLES; iOS only understands Metal. Both backends
//! here lower to Metal — the choice is *which driver* does the translation:
//!
//! - KosmicKrisp: Mesa Vulkan 1.4 on Metal 4 (A14+ / iOS 26+). This is what
//!   upstream Kernarium/Andarium embeds as a framework linked directly into the
//!   process (no Vulkan loader discovery). It is NOT blocked on iOS — the hard
//!   requirement is Metal 4, which iOS 26+ devices have. The iOS Simulator and
//!   A11-A13 devices lack Metal 4, so they cannot use it.
//! - MoltenVK: Vulkan portable subset on Metal 2/3 (A11+ / iOS 16+). Khronos
//!   recommends it for iOS generally; it is the fallback on pre-Metal-4 devices.
//!
//! Both conditions — an A14+ GPU *and* iOS 26+ — must hold for KosmicKrisp;
//! `resolve_with_os` models that. This is pure data/logic (no platform crates), so it
//! cross-compiles to `aarch64-apple-ios` and is fully host-testable. Swift reads
//! the same decision through the FFI in `ffi.rs`, keeping one source of truth
//! for the device→backend mapping that the M4 graphics stack depends on.

/// The Vulkan driver that lowers guest Vulkan commands to Metal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VulkanBackend {
    KosmicKrisp,
    MoltenVK,
}

impl VulkanBackend {
    pub fn label(self) -> &'static str {
        match self {
            VulkanBackend::KosmicKrisp => "KosmicKrisp",
            VulkanBackend::MoltenVK => "MoltenVK",
        }
    }

    /// KosmicKrisp needs Metal 4, available on A14+ and iOS 26+ only.
    pub fn requires_metal4(self) -> bool {
        self == VulkanBackend::KosmicKrisp
    }
}

/// Host GPU class, derived from the hardware model identifier and OS version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceGPUClass {
    /// Metal 4 capable: A14+ (iPhone 12 / iPad Air 4) or Apple silicon, iOS 26+.
    Metal4,
    /// Metal 3 or below: A11–A13 / older iPads.
    Legacy,
    /// Unrecognised model — negotiate conservatively.
    Unknown,
}

impl DeviceGPUClass {
    pub fn supports_kosmic_krisp(self) -> bool {
        self == DeviceGPUClass::Metal4
    }

    pub fn label(self) -> &'static str {
        match self {
            DeviceGPUClass::Metal4 => "Metal 4 (A14+ / M series)",
            DeviceGPUClass::Legacy => "Metal 3 and below (A11–A13 / older iPad)",
            DeviceGPUClass::Unknown => "Unknown chip",
        }
    }
}

/// Map an `hw.machine` identifier (e.g. `iPhone10,3` = iPhone X / A11,
/// `iPhone13,1` = iPhone 12 / A14, `Mac15,3` = Apple silicon) to a GPU class.
///
/// Metal 4 starts at model-major 13 for both iPhone and iPad (first A14
/// devices); Apple silicon Macs in "Designed for iPad" mode all support it.
pub fn classify_device(model: &str) -> DeviceGPUClass {
    let lower = model.to_ascii_lowercase();
    if lower.starts_with("mac") {
        return DeviceGPUClass::Metal4;
    }
    let tail = if let Some(t) = lower.strip_prefix("iphone") {
        t
    } else if let Some(t) = lower.strip_prefix("ipad") {
        t
    } else if lower.starts_with("ipod") {
        return DeviceGPUClass::Legacy;
    } else {
        return DeviceGPUClass::Unknown;
    };
    let major_text = tail.split(',').next().unwrap_or("");
    match major_text.parse::<u32>() {
        Ok(major) if major >= 13 => DeviceGPUClass::Metal4,
        Ok(_) => DeviceGPUClass::Legacy,
        Err(_) => DeviceGPUClass::Unknown,
    }
}

/// The resolved graphics configuration for a device + user request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphicsChainInfo {
    pub device: DeviceGPUClass,
    pub requested: VulkanBackend,
    pub effective: VulkanBackend,
}

impl GraphicsChainInfo {
    /// True when the request was downgraded to fit the device.
    pub fn was_downgraded(&self) -> bool {
        self.requested != self.effective
    }

    /// GLES front-end is the same on every device (Mesa Virgl + Zink → Vulkan);
    /// only the Vulkan tail differs by backend.
    pub fn gles_chain(&self) -> &'static str {
        "OpenGL 4.6 / GLES 3.2 → Mesa Virgl + Zink → Vulkan"
    }

    pub fn vulkan_chain_label(&self) -> &'static str {
        self.effective.label()
    }
}

/// Minimum iOS major version that exposes the Metal 4 runtime KosmicKrisp needs.
pub const METAL4_MIN_IOS: u32 = 26;

/// Whether the *combination* of hardware class and OS version can host Metal 4.
/// An A14 device still on iOS 25 has the silicon but not the Metal 4 runtime,
/// so KosmicKrisp cannot load — exactly why upstream requires iOS 26+.
pub fn metal4_available(device: DeviceGPUClass, ios_major: u32) -> bool {
    device.supports_kosmic_krisp() && ios_major >= METAL4_MIN_IOS
}

/// Negotiate with the OS version taken into account. Prefer KosmicKrisp only
/// when Metal 4 is really available; otherwise fall back to MoltenVK (Metal 2/3).
pub fn resolve_with_os(
    requested: VulkanBackend,
    device: DeviceGPUClass,
    ios_major: u32,
) -> GraphicsChainInfo {
    let effective = if requested.requires_metal4() && !metal4_available(device, ios_major) {
        VulkanBackend::MoltenVK
    } else {
        requested
    };
    GraphicsChainInfo {
        device,
        requested,
        effective,
    }
}

/// Resolve with no OS knowledge (assume a current OS). Kept for callers that
/// only have the model identifier; Swift should prefer `resolve_with_os`.
pub fn resolve(requested: VulkanBackend, device: DeviceGPUClass) -> GraphicsChainInfo {
    resolve_with_os(requested, device, METAL4_MIN_IOS)
}

/// First-run default backend for a device class (assumes current OS).
pub fn default_backend(device: DeviceGPUClass) -> VulkanBackend {
    default_backend_with_os(device, METAL4_MIN_IOS)
}

/// Default backend given both hardware and OS. On iPhone X (A11) or an A14
/// device stuck on iOS 16-25, this is MoltenVK — the Metal-2 fallback path.
pub fn default_backend_with_os(device: DeviceGPUClass, ios_major: u32) -> VulkanBackend {
    if metal4_available(device, ios_major) {
        VulkanBackend::KosmicKrisp
    } else {
        VulkanBackend::MoltenVK
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_devices() {
        assert_eq!(classify_device("iPhone10,3"), DeviceGPUClass::Legacy); // X / A11
        assert_eq!(classify_device("iPhone13,1"), DeviceGPUClass::Metal4); // 12 / A14
        assert_eq!(classify_device("iPhone18,1"), DeviceGPUClass::Metal4); // 17 Pro Max
        assert_eq!(classify_device("iPad13,1"), DeviceGPUClass::Metal4); // Air 4 / A14
        assert_eq!(classify_device("iPad7,1"), DeviceGPUClass::Legacy); // older iPad
        assert_eq!(classify_device("Mac15,3"), DeviceGPUClass::Metal4); // Apple silicon
        assert_eq!(classify_device("iPod9,1"), DeviceGPUClass::Legacy);
        assert_eq!(classify_device("unknown"), DeviceGPUClass::Unknown);
        // Case-insensitive.
        assert_eq!(classify_device("IPHONE13,1"), DeviceGPUClass::Metal4);
    }

    #[test]
    fn negotiates_backend_by_device() {
        // Metal 4 device honours either request.
        let c = resolve(VulkanBackend::KosmicKrisp, DeviceGPUClass::Metal4);
        assert_eq!(c.effective, VulkanBackend::KosmicKrisp);
        assert!(!c.was_downgraded());

        // Legacy device requesting KosmicKrisp is downgraded to MoltenVK.
        let c = resolve(VulkanBackend::KosmicKrisp, DeviceGPUClass::Legacy);
        assert_eq!(c.effective, VulkanBackend::MoltenVK);
        assert!(c.was_downgraded());

        // MoltenVK works everywhere, never downgraded.
        let c = resolve(VulkanBackend::MoltenVK, DeviceGPUClass::Legacy);
        assert_eq!(c.effective, VulkanBackend::MoltenVK);
        assert!(!c.was_downgraded());
    }

    #[test]
    fn defaults_and_labels() {
        assert_eq!(default_backend(DeviceGPUClass::Metal4), VulkanBackend::KosmicKrisp);
        assert_eq!(default_backend(DeviceGPUClass::Legacy), VulkanBackend::MoltenVK);
        assert_eq!(default_backend(DeviceGPUClass::Unknown), VulkanBackend::MoltenVK);
        assert_eq!(VulkanBackend::KosmicKrisp.label(), "KosmicKrisp");
        assert!(VulkanBackend::KosmicKrisp.requires_metal4());
        assert!(!VulkanBackend::MoltenVK.requires_metal4());
        assert!(DeviceGPUClass::Metal4.supports_kosmic_krisp());
        assert!(!DeviceGPUClass::Legacy.supports_kosmic_krisp());
    }

    #[test]
    fn metal4_needs_both_hardware_and_ios26() {
        // A14 hardware + iOS 26 -> KosmicKrisp OK.
        assert!(metal4_available(DeviceGPUClass::Metal4, 26));
        // Same A14 hardware but older OS: no Metal 4 runtime -> MoltenVK fallback.
        assert!(!metal4_available(DeviceGPUClass::Metal4, 25));
        assert!(!metal4_available(DeviceGPUClass::Metal4, 16));
        // A11 never has Metal 4 regardless of OS.
        assert!(!metal4_available(DeviceGPUClass::Legacy, 26));
        assert!(!metal4_available(DeviceGPUClass::Unknown, 26));

        // 17 Pro Max on iOS 26.3: KosmicKrisp.
        let c = resolve_with_os(VulkanBackend::KosmicKrisp, DeviceGPUClass::Metal4, 26);
        assert_eq!(c.effective, VulkanBackend::KosmicKrisp);
        assert!(!c.was_downgraded());

        // iPhone X / A11 on iOS 16.7: silently downgraded to MoltenVK.
        let c = resolve_with_os(VulkanBackend::KosmicKrisp, DeviceGPUClass::Legacy, 16);
        assert_eq!(c.effective, VulkanBackend::MoltenVK);
        assert!(c.was_downgraded());

        // A14 but iOS 16 (old device, pre iOS 26): also MoltenVK.
        let c = resolve_with_os(VulkanBackend::KosmicKrisp, DeviceGPUClass::Metal4, 16);
        assert_eq!(c.effective, VulkanBackend::MoltenVK);
        assert!(c.was_downgraded());

        // Default follows the same rule.
        assert_eq!(default_backend_with_os(DeviceGPUClass::Metal4, 26), VulkanBackend::KosmicKrisp);
        assert_eq!(default_backend_with_os(DeviceGPUClass::Metal4, 25), VulkanBackend::MoltenVK);
        assert_eq!(default_backend_with_os(DeviceGPUClass::Legacy, 16), VulkanBackend::MoltenVK);
    }

    #[test]
    fn gles_chain_is_device_independent() {
        let a = resolve(VulkanBackend::KosmicKrisp, DeviceGPUClass::Metal4);
        let b = resolve(VulkanBackend::MoltenVK, DeviceGPUClass::Legacy);
        assert_eq!(a.gles_chain(), b.gles_chain()); // Zink front-end is common
        assert_ne!(a.vulkan_chain_label(), b.vulkan_chain_label()); // tail differs
    }
}
