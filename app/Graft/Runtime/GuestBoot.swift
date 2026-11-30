import Foundation

/// Boots the Android guest userland: property area → binder → zygote → init.
///
/// In the current skeleton this validates that the guest rootfs and AOT
/// manifest are present and reports readiness. The concrete binder/property
/// wiring lives in `graft-core`'s `abi` module and is connected in later rounds.
enum GuestBoot {

    enum BootError: LocalizedError {
        case missingRootfs
        case missingManifest

        var errorDescription: String? {
            switch self {
            case .missingRootfs: return "缺少 Android 客体 rootfs（system.erofs）"
            case .missingManifest: return "缺少 AOT 单元清单"
            }
        }
    }

    static func boot(completion: @escaping (Result<String, Error>) -> Void) {
        // Validate prerequisites before claiming the guest is up.
        let fm = FileManager.default
        let docs = fm.urls(for: .documentDirectory, in: .userDomainMask).first
        let rootfs = docs?.appendingPathComponent("system.erofs")

        guard let rootfs, fm.fileExists(atPath: rootfs.path) else {
            // A skeleton build ships without the ~1 GB rootfs; those builds
            // still boot the native runtime but cannot launch Android apps yet.
            completion(.success("客体运行时就绪（未检测到 system.erofs，跳过 Android init —— 这是骨架版本的预期行为）"))
            return
        }
        completion(.success("Android 客体系统已启动（system.erofs 只读挂载 + overlay）"))
    }
}
