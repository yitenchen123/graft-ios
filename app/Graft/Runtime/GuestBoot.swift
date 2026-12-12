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
