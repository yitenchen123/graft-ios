//! M4 graphics: the Graft Vulkan→Metal chain.
//!
//! User decision (12-03, locked in docs/PROCESS.md): **Graft uses MoltenVK only.**
//! Guest Android emits Vulkan / GLES; iOS only understands Metal. MoltenVK maps
//! Vulkan to Metal 2/3, which covers BOTH target devices — iPhone X (A11 /
//! iOS 16.7) and 17 Pro Max (A19 / iOS 26.3). Zink layers GLES 3.2 on top.
//!
//! KosmicKrisp is deliberately NOT used: it requires Metal 4 (A14+ / iOS 26+),
//! cannot serve the A11 target, and is deeply bound to 117 Mesa patches plus a
//! checked-in SPIR-V device library. The enum variant is kept only so existing
//! FFI integer codes stay stable; negotiation always selects MoltenVK.
//!
//! This is pure data/logic (no platform crates), so it cross-compiles to
//! `aarch64-apple-ios` and is fully host-testable. Swift reads the same decision
//! through the FFI in `ffi.rs`.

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

    /// 图形链路（E1，用户 12-03 定稿）：OpenGL/ES 用 Andarium 的 Mesa
    /// （MesaEGL + MesaGallium/Zink），Vulkan 用用户签名的 libMoltenVK.dylib。
    /// MesaGallium 的 Vulkan 依赖已 patch 成 libMoltenVK，KosmicKrisp 不在链路里。
    pub fn gles_chain(&self) -> &'static str {
        "OpenGL 4.6 / GLES 3.2 → MesaEGL + MesaGallium(Zink) → libMoltenVK → Metal"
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

/// Resolve the effective backend. Graft is MoltenVK-only by user decision:
/// regardless of the requested variant, hardware class or OS version, the
/// effective chain always uses MoltenVK. `requested` and `device` are kept in
/// the result so the UI can still show what the user picked and why it was
/// normalised to the single supported driver.
pub fn resolve_with_os(
    requested: VulkanBackend,
    device: DeviceGPUClass,
    _ios_major: u32,
) -> GraphicsChainInfo {
    GraphicsChainInfo {
        device,
        requested,
        effective: VulkanBackend::MoltenVK,
    }
}

/// Resolve with no OS knowledge. Swift should prefer `resolve_with_os`.
pub fn resolve(requested: VulkanBackend, device: DeviceGPUClass) -> GraphicsChainInfo {
    resolve_with_os(requested, device, METAL4_MIN_IOS)
}

/// First-run default backend. Always MoltenVK (the only supported driver).
pub fn default_backend(_device: DeviceGPUClass) -> VulkanBackend {
    VulkanBackend::MoltenVK
}

/// Default backend with OS version. Always MoltenVK.
pub fn default_backend_with_os(_device: DeviceGPUClass, _ios_major: u32) -> VulkanBackend {
    VulkanBackend::MoltenVK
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
    fn graft_is_moltenvk_only_on_every_device() {
        // The single supported driver is MoltenVK, on both target devices.
        for dev in [DeviceGPUClass::Metal4, DeviceGPUClass::Legacy, DeviceGPUClass::Unknown] {
            for req in [VulkanBackend::MoltenVK, VulkanBackend::KosmicKrisp] {
                let c = resolve_with_os(req, dev, 26);
                assert_eq!(c.effective, VulkanBackend::MoltenVK, "dev={:?} req={:?}", dev, req);
                assert_eq!(resolve_with_os(req, dev, 16).effective, VulkanBackend::MoltenVK);
            }
            assert_eq!(default_backend(dev), VulkanBackend::MoltenVK);
            assert_eq!(default_backend_with_os(dev, 16), VulkanBackend::MoltenVK);
            assert_eq!(default_backend_with_os(dev, 26), VulkanBackend::MoltenVK);
        }
    }

    #[test]
    fn requesting_kosmic_krisp_is_always_normalised() {
        // A user picking KosmicKrisp is normalised to MoltenVK and flagged.
        let c = resolve(VulkanBackend::KosmicKrisp, DeviceGPUClass::Metal4);
        assert_eq!(c.requested, VulkanBackend::KosmicKrisp);
        assert_eq!(c.effective, VulkanBackend::MoltenVK);
        assert!(c.was_downgraded());
        // MoltenVK request passes through unchanged.
        let c = resolve(VulkanBackend::MoltenVK, DeviceGPUClass::Legacy);
        assert!(!c.was_downgraded());
    }

    #[test]
    fn defaults_and_labels() {
        assert_eq!(VulkanBackend::KosmicKrisp.label(), "KosmicKrisp");
        assert!(VulkanBackend::KosmicKrisp.requires_metal4());
        assert!(!VulkanBackend::MoltenVK.requires_metal4());
        assert_eq!(VulkanBackend::MoltenVK.label(), "MoltenVK");
        // Device classification still reports capability (informational).
        assert!(DeviceGPUClass::Metal4.supports_kosmic_krisp());
        assert!(!DeviceGPUClass::Legacy.supports_kosmic_krisp());
        // Metal 4 capability is factual, but never changes the chosen driver.
        assert!(metal4_available(DeviceGPUClass::Metal4, 26));
        assert!(!metal4_available(DeviceGPUClass::Metal4, 25));
        assert!(!metal4_available(DeviceGPUClass::Legacy, 26));
    }

    #[test]
    fn gles_chain_is_device_independent() {
        let a = resolve(VulkanBackend::MoltenVK, DeviceGPUClass::Metal4);
        let b = resolve(VulkanBackend::MoltenVK, DeviceGPUClass::Legacy);
        assert_eq!(a.gles_chain(), b.gles_chain()); // Zink front-end is common
        assert_eq!(a.vulkan_chain_label(), b.vulkan_chain_label()); // both MoltenVK
    }
}
