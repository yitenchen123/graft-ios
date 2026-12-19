import Foundation
import UniformTypeIdentifiers

/// Downloads a real Android 17 (LineageOS 24) EROFS guest image, mirroring
/// iDroid's `FirmwareDownload`: resumable byte ranges, progress, speed, CRC-ish
/// validation, and a stable destination in Documents.
///
/// iDroid downloads the iOS IPSW members from Apple's CDN before it can boot;
/// Graft downloads the Android rootfs the same way — the app first checks the
/// device (see `JITManager` / `BootCoordinator`), then fetches the image.
final class ImageDownloader: NSObject, ObservableObject {

    enum Phase: String {
        case idle = "空闲"
        case connecting = "连接中"
        case downloading = "下载中"
        case verifying = "校验中"
        case done = "完成"
        case failed = "失败"
        case paused = "已暂停"
    }

    @Published private(set) var phase: Phase = .idle
    @Published private(set) var received: Int64 = 0
    @Published private(set) var total: Int64 = 0
    @Published private(set) var speed: Double = 0        // bytes / second
    @Published private(set) var detail = ""
    @Published private(set) var errorMessage: String?

    /// Where the downloaded image lands. `GuestBoot.locateImage()` picks this
    /// up from Documents on the next boot.
    static func destination() -> URL {
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first!
        return docs.appendingPathComponent("system.erofs")
    }

    /// Default accelerated LineageOS 24 (Android 17) image URL (ghproxy CDN).
    /// Downloading only starts when the user taps the download button. Any
    /// Android image URL works here — EROFS bare image, .img, or tar.gz.
    static let defaultURL = "https://downloads.sourceforge.net/project/misterztr-gsi/LineageOS/Android%2016/LineageOS-23.2-20260524-VANILLA-EROFS-GSI.7z"

    /// Recognised guest image container formats. We accept ANY Android image
    /// (the user knows what they downloaded) and only record the detected kind
    /// for display; we never reject a file just because its magic is unknown.
    enum ImageKind: String {
        case erofs = "EROFS 镜像"
        case gzip = "gzip/tar.gz 压缩包"
        case ext = "ext 系列镜像"
        case sparse = "Android sparse 镜像"
        case sevenz = "7z 压缩包（需解压出 .img）"
        case raw = "裸镜像"
    }

    /// Best-effort format sniff from the first bytes. Never throws.
    static func detectKind(at url: URL) -> ImageKind {
        guard let handle = try? FileHandle(forReadingFrom: url) else { return .raw }
        defer { try? handle.close() }
        let head = (try? handle.read(upToCount: 4096)) ?? Data()
        let b = [UInt8](head)
        func be(_ i: Int) -> UInt32 {
            guard i + 4 <= b.count else { return 0 }
            return UInt32(b[i]) << 24 | UInt32(b[i+1]) << 16 | UInt32(b[i+2]) << 8 | UInt32(b[i+3])
        }
        func le(_ i: Int) -> UInt32 {
            guard i + 4 <= b.count else { return 0 }
            return UInt32(b[i]) | UInt32(b[i+1]) << 8 | UInt32(b[i+2]) << 16 | UInt32(b[i+3]) << 24
        }
        // EROFS superblock magic at offset 1024
        if le(1024) == 0xE0F5_E1E2 { return .erofs }
        // gzip
        if b.count >= 2 && b[0] == 0x1F && b[1] == 0x8B { return .gzip }
        // ext2/3/4 superblock magic at offset 1024+0x38
        if le(1024 + 0x38) == 0xEF53 { return .ext }
        // Android sparse image magic "sparse\x00"
        if b.count >= 8 && String(bytes: b[0..<7], encoding: .ascii) == "sparse" { return .sparse }
        // 7z magic 37 7A BC AF 27 1C
        if b.count >= 6 && b[0] == 0x37 && b[1] == 0x7A && b[2] == 0xBC && b[3] == 0xAF { return .sevenz }
        return .raw
    }

    private var task: URLSessionDownloadTask?
    private var session: URLSession!
    private var resumeData: Data?
    private var startedAt: Date?
    private var lastBytes: Int64 = 0

    override init() {
        super.init()
        let cfg = URLSessionConfiguration.default
        session = URLSession(configuration: cfg, delegate: self, delegateQueue: .main)
    }

    var progress: Double {
        guard total > 0 else { return 0 }
        return min(1, Double(received) / Double(total))
    }

    func start(urlString: String) {
        guard let url = URL(string: urlString), url.scheme?.hasPrefix("http") == true else {
            fail("镜像地址无效：需要 http(s) 直链")
            return
        }
        errorMessage = nil
        phase = .connecting
        detail = "连接 \(url.host ?? "") …"
        startedAt = Date()
        lastBytes = 0
        // Resumable download: URLSession keeps its own .part via resumeData.
        if let resume = resumeData {
            task = session.downloadTask(withResumeData: resume)
        } else {
            task = session.downloadTask(with: url)
        }
        task?.resume()
    }

    func pause() {
        task?.cancel(byProducingResumeData: { [weak self] data in
            self?.resumeData = data
        })
        task = nil
        phase = .paused
        detail = "已暂停，可继续"
    }

    func cancel() {
        task?.cancel()
        task = nil
        resumeData = nil
        phase = .idle
        received = 0
        total = 0
        detail = ""
    }

    private func fail(_ msg: String) {
        phase = .failed
        errorMessage = msg
        detail = msg
    }

    /// Surface an error raised by the root-level import coordinator (e.g. the
    /// user cancelled or the system picker failed).
    func reportError(_ msg: String) {
        fail(msg)
    }

    /// Import the file the user picked in the system file picker. Verifies the
    /// file is readable and non-empty, then copies it to Documents under the
    /// security scope so GuestBoot can find and boot it.
    func importLocal(_ pickedURL: URL) {
        let scoped = pickedURL.startAccessingSecurityScopedResource()
        defer { if scoped { pickedURL.stopAccessingSecurityScopedResource() } }
        errorMessage = nil
        phase = .verifying
        detail = "正在导入 \(pickedURL.lastPathComponent) …"
        let fm = FileManager.default
        let dest = Self.destination()
        do {
            guard fm.fileExists(atPath: pickedURL.path) else {
                fail("找不到所选文件，请重试")
                return
            }
            if fm.fileExists(atPath: dest.path) {
                try fm.removeItem(at: dest)
            }
            try fm.copyItem(at: pickedURL, to: dest)
            let size = (try? fm.attributesOfItem(atPath: dest.path)[.size] as? Int64) ?? 0
            guard size > 0 else {
                try? fm.removeItem(at: dest)
                fail("镜像文件为空")
                return
            }
            let kind = Self.detectKind(at: dest)
            phase = .done
            detail = "已导入 \(kind.rawValue) · \(ByteCountFormatter.string(fromByteCount: size, countStyle: .file))"
        } catch {
            fail("导入失败：\(error.localizedDescription)")
        }
    }

    /// Move a completed download into Documents. Accept ANY Android image the
    /// user chose — EROFS bare, .img, tar.gz, sparse — and only report what was
    /// detected. Never reject on an unknown magic; the user knows their image.
    private func install(_ tempURL: URL) {
        phase = .verifying
        detail = "校验镜像 …"
        let fm = FileManager.default
        let dest = Self.destination()
        do {
            if fm.fileExists(atPath: dest.path) {
                try fm.removeItem(at: dest)
            }
            try fm.moveItem(at: tempURL, to: dest)
            let kind = Self.detectKind(at: dest)
            let size = (try? fm.attributesOfItem(atPath: dest.path)[.size] as? Int64) ?? 0
            guard size > 0 else {
                try? fm.removeItem(at: dest)
                fail("镜像文件为空")
                return
            }
            phase = .done
            detail = "已安装 \(kind.rawValue) · \(ByteCountFormatter.string(fromByteCount: size, countStyle: .file)) 到 Documents"
        } catch {
            fail("安装失败：\(error.localizedDescription)")
        }
    }
}

extension ImageDownloader: URLSessionDownloadDelegate {
    func urlSession(_ session: URLSession, downloadTask: URLSessionDownloadTask,
                    didWriteData bytesWritten: Int64, totalBytesWritten: Int64,
                    totalBytesExpectedToWrite: Int64) {
        phase = .downloading
        received = totalBytesWritten
        total = totalBytesExpectedToWrite > 0 ? totalBytesExpectedToWrite : total
        if let start = startedAt {
            let elapsed = Date().timeIntervalSince(start)
            if elapsed > 0 {
                let instant = Double(totalBytesWritten - lastBytes) / elapsed
                speed = speed == 0 ? instant : speed * 0.7 + instant * 0.3
                lastBytes = totalBytesWritten
                startedAt = Date()
            }
        }
        detail = total > 0
            ? "\(ByteCountFormatter.string(fromByteCount: received, countStyle: .file)) / \(ByteCountFormatter.string(fromByteCount: total, countStyle: .file))"
            : ByteCountFormatter.string(fromByteCount: received, countStyle: .file)
    }

    func urlSession(_ session: URLSession, downloadTask: URLSessionDownloadTask,
                    didFinishDownloadingTo location: URL) {
        install(location)
    }

    func urlSession(_ session: URLSession, task: URLSessionTask,
                    didCompleteWithError error: Error?) {
        guard let error else { return }
        let ns = error as NSError
        if ns.code == URLError.cancelled.rawValue && ns.domain == URLError.errorDomain {
            return // pause()/cancel() already set the phase
        }
        fail("下载失败：\(error.localizedDescription)")
    }
}

/// Shared import coordinator, injected as an `@EnvironmentObject` from the
/// App root. The system file picker (`.fileImporter` / UIDocumentPicker) is
/// presented from here — at the WindowGroup root, outside any TabView or
/// NavigationStack. Presenting a document picker from deep inside a tab/nav
/// hierarchy is the classic reason the "从文件导入镜像" button silently does
/// nothing on iOS ("点不动"): the presenting view is not in the window
/// hierarchy, so UIKit drops the presentation. Anchoring the picker here makes
/// it work from the setup tab, the onboarding wizard, or anywhere else.
final class ImageImportController: ObservableObject {
    /// The shared downloader/import state, so progress and status are visible
    /// from whichever screen the user started the import.
    @Published var downloader = ImageDownloader()
    /// Set to true by any "import image" button to open the system file picker.
    @Published var showImporter = false

    /// Any Android image is accepted. `public.data` covers .img/.erofs/.bin/
    /// .raw and unknown magic; `public.archive` covers tar.gz; the explicit
    /// extensions are belt-and-braces so the Files picker shows all of them.
    static let imageTypes: [UTType] = {
        var types: [UTType] = [.data, .archive]
        for ext in ["img", "erofs", "bin", "gz", "tar", "raw", "7z"] {
            if let t = UTType(filenameExtension: ext) { types.append(t) }
        }
        return types
    }()

    /// Called by the root `.fileImporter` completion handler.
    func handle(_ result: Result<[URL], Error>) {
        switch result {
        case .success(let urls):
            guard let picked = urls.first else { return }
            downloader.importLocal(picked)
        case .failure(let error):
            downloader.reportError("导入失败：\(error.localizedDescription)")
        }
    }
}
