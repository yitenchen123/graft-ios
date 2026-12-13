import Foundation

/// Locates the Android guest system image.
///
/// The Android 17 (LineageOS 24) rootfs can come from two places, mirroring
/// iDroid (which downloads its IPSW before booting): a build-time bundled image
/// for a self-contained IPA, or a real image the user downloads with
/// `ImageDownloader` into Documents (preferred, checked first after bundle).
///
/// Validation and boot sequencing live in `BootCoordinator` — this type only
/// answers "where is the image", so a missing or placeholder image can never
/// be mistaken for a successful boot.
enum GuestBoot {

    /// Where the guest image was found, for the boot pipeline to report.
    enum ImageLocation {
        case found(URL, origin: String)
        case missing
    }

    /// Resolve the guest image without validating it.
    ///
    /// Order: the image bundled in the IPA first, then an optional user
    /// replacement in Documents (handy for testing a newer build without
    /// reinstalling the app).
    static func locateImage(documentsURL: URL? = nil) -> ImageLocation {
        let fm = FileManager.default

        if let bundled = Bundle.main.url(forResource: "system", withExtension: "erofs"),
           fm.fileExists(atPath: bundled.path) {
            return .found(bundled, origin: "IPA 内置")
        }

        let docs = documentsURL ?? fm.urls(for: .documentDirectory, in: .userDomainMask).first
        if let docs {
            let candidate = docs.appendingPathComponent("system.erofs")
            if fm.fileExists(atPath: candidate.path) {
                return .found(candidate, origin: "Documents 替换")
            }
        }

        return .missing
    }

    /// Locate the self-built Android UML/Darwin kernel (`vmlinux`). Like the
    /// image, it can ship in the IPA (CI injects it) or be downloaded into
    /// Documents. An absent kernel is reported, never faked.
    /// A real AArch64 vmlinux is well over 100 MB; anything smaller is the
    /// repo placeholder and must not be reported as a usable kernel.
    static let minKernelSize: Int64 = 100 * 1024 * 1024

    private static func isUsableKernel(_ url: URL, fm: FileManager) -> Bool {
        guard let size = try? fm.attributesOfItem(atPath: url.path)[.size] as? Int64 else {
            return false
        }
        return size >= minKernelSize
    }

    static func locateKernel(documentsURL: URL? = nil) -> ImageLocation {
        let fm = FileManager.default

        if let bundled = Bundle.main.url(forResource: "vmlinux", withExtension: "bin"),
           fm.fileExists(atPath: bundled.path), isUsableKernel(bundled, fm: fm) {
            return .found(bundled, origin: "IPA 内置内核")
        }

        let docs = documentsURL ?? fm.urls(for: .documentDirectory, in: .userDomainMask).first
        if let docs {
            for name in ["vmlinux", "vmlinux.bin"] {
                let candidate = docs.appendingPathComponent(name)
                if fm.fileExists(atPath: candidate.path), isUsableKernel(candidate, fm: fm) {
                    return .found(candidate, origin: "Documents 内核")
                }
            }
        }

        return .missing
    }

    /// Stable URL of the compiled kernel Release asset. The downloader fetches
    /// this; `ImageDownloader` decompresses xz into Documents as `vmlinux`.
    static let kernelURL = "https://github.com/yitenchen123/graft-linux-kernel/releases/download/vmlinux-6.18-android-uml-darwin/vmlinux.xz"

    /// EROFS images smaller than this cannot hold an Android userland; they
    /// are CI placeholders that pass superblock validation only.
    static let realImageThreshold: Int64 = 4 * 1024 * 1024

    /// True when the file at `url` is large enough to be a real Android image.
    static func isRealImage(at url: URL) -> Bool {
        let size = (try? FileManager.default
            .attributesOfItem(atPath: url.path)[.size] as? Int64) ?? 0
        return size > realImageThreshold
    }
}
