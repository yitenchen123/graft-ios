import Foundation
import Combine

/// Drives the self-developed `graft-core` execution chain from the UI so the
/// user can see, on device, exactly what the runtime can and cannot do today.
///
/// Three real measurements, all computed by the Rust core:
///
/// 1. **Interpreter run** — load a real AArch64 ELF and execute it on the
///    single-step interpreter, returning captured stdout.
/// 2. **Block-engine run** — same ELF through the pure-data block interpreter
///    (the no-JIT fast path), reporting decoded-block cache hits/misses.
/// 3. **Native passthrough coverage** — measure how much of the entry code can
///    run verbatim on the A-series CPU, as a real percentage.
///
/// Nothing is simulated. If the core is not linked, every run reports failure.
final class ExecutionLab: ObservableObject {

    enum Sample: String, CaseIterable, Identifiable {
        case hello = "hello.elf"
        case syscalls = "syscalls.elf"

        var id: String { rawValue }

        var title: String {
            switch self {
            case .hello: return "hello.elf — write(1) 冒烟"
            case .syscalls: return "syscalls.elf — syscall 链"
            }
        }

        var blurb: String {
            switch self {
            case .hello: return "静态 AArch64 ELF，调用 write(1, \"hello\")，验证加载 + 执行 + stdout 回传"
            case .syscalls: return "多 syscall 序列，验证 openat/read/close/exit 分派"
            }
        }
    }

    struct RunResult: Identifiable {
        let id = UUID()
        let sample: Sample
        let engine: String
        let output: String
        let exitCode: Int32
        let errorCode: Int32
        let blockHits: UInt64
        let blockMisses: UInt64
        let elapsed: TimeInterval
        let succeeded: Bool

        var hitRate: Double {
            let total = blockHits + blockMisses
            guard total > 0 else { return 0 }
            return Double(blockHits) / Double(total)
        }
    }

    struct CoverageReport {
        let percent: Double
        let total: UInt32
        let verbatim: UInt32
        let relocated: UInt32
        let internalBranch: UInt32
        let returns: UInt32
        let boundary: UInt32
    }

    @Published private(set) var runs: [RunResult] = []
    @Published private(set) var coverage: CoverageReport?
    @Published private(set) var isRunning = false
    @Published private(set) var lastError: String?

    /// Fixture ELFs are compiled by `core/tests/fixtures/make_fixtures.py` and
    /// copied into the app bundle by CI. When absent the lab says so.
    func fixtureBytes(_ sample: Sample) -> [UInt8]? {
        guard let url = Bundle.main.url(forResource: sample.rawValue,
                                        withExtension: nil,
                                        subdirectory: "Fixtures")
                ?? Bundle.main.url(forResource: sample.rawValue, withExtension: nil),
              let data = try? Data(contentsOf: url) else { return nil }
        return [UInt8](data)
    }

    func hasFixtures: Bool {
        Sample.allCases.allSatisfy { fixtureBytes($0) != nil }
    }

    // MARK: - Runs

    func run(_ sample: Sample, blockEngine: Bool) {
        guard !isRunning else { return }
        guard let bytes = fixtureBytes(sample) else {
            lastError = "未找到测试固件 \(sample.rawValue)（CI 未打入 Fixtures）"
            return
        }
        isRunning = true
        lastError = nil

        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            let start = Date()
            let result: GraftFFI.GuestResult = blockEngine
                ? GraftFFI.runELFBlock(bytes)
                : GraftFFI.runELF(bytes)
            let elapsed = Date().timeIntervalSince(start)

            let run = RunResult(
                sample: sample,
                engine: blockEngine ? "块解释器" : "单步解释器",
                output: result.output,
                exitCode: result.exitCode,
                errorCode: result.errorCode,
                blockHits: result.blockHits,
                blockMisses: result.blockMisses,
                elapsed: elapsed,
                succeeded: result.succeeded
            )
            DispatchQueue.main.async {
                self?.runs.insert(run, at: 0)
                if self?.runs.count ?? 0 > 12 { self?.runs.removeLast() }
                self?.isRunning = false
                if !run.succeeded {
                    self?.lastError = "执行失败（错误码 \(run.errorCode)）"
                }
            }
        }
    }

    func measureCoverage(_ sample: Sample) {
        guard let bytes = fixtureBytes(sample) else {
            lastError = "未找到测试固件 \(sample.rawValue)"
            return
        }
        guard let c = GraftFFI.jitCoverage(bytes, maxWords: 32) else {
            lastError = "覆盖率分析失败"
            return
        }
        coverage = CoverageReport(
            percent: c.percent,
            total: c.total,
            verbatim: c.verbatim,
            relocated: c.relocated,
            internalBranch: c.internalBranch,
            returns: c.returns,
            boundary: c.boundary
        )
    }

    func clear() {
        runs.removeAll()
        coverage = nil
        lastError = nil
    }
}
