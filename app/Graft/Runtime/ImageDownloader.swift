import Foundation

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

    /// Default LineageOS 24 (Android 17) image URL. Users paste a direct
    /// `system.erofs` link from a LineageOS build; empty means "use the image
    /// bundled in the IPA". A LineageOS rootfs is ~1 GB (AOT builds smaller),
    /// far smaller than the ~10.8 GB iOS firmware iDroid downloads.
    static let defaultURL = ""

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

    /// Move a completed temp file into Documents and validate the EROFS magic
    /// before it can ever be selected by the boot pipeline.
    private func install(_ tempURL: URL) {
        phase = .verifying
        detail = "校验 EROFS 超级块 …"
        let fm = FileManager.default
        let dest = Self.destination()
        do {
            if fm.fileExists(atPath: dest.path) {
                try fm.removeItem(at: dest)
            }
            try fm.moveItem(at: tempURL, to: dest)
            // Magic check: EROFS superblock magic 0xE0F5E1E2 at offset 1024.
            let handle = try FileHandle(forReadingFrom: dest)
            defer { try? handle.close() }
            try handle.seek(toOffset: 1024)
            guard let head = try handle.read(upToCount: 4), head.count == 4 else {
                try? fm.removeItem(at: dest)
                fail("镜像无 EROFS 超级块")
                return
            }
            let magic = head.withUnsafeBytes { $0.load(as: UInt32.self).littleEndian }
            guard magic == 0xE0F5_E1E2 else {
                try? fm.removeItem(at: dest)
                fail(String(format: "EROFS 魔数不符：0x%08X", magic))
                return
            }
            let size = (try? fm.attributesOfItem(atPath: dest.path)[.size] as? Int64) ?? 0
            phase = .done
            detail = "已安装 \(ByteCountFormatter.string(fromByteCount: size, countStyle: .file)) 到 Documents"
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
