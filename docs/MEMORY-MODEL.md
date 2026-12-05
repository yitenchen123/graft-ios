# Graft 的内存模型：为什么不需要 EVA

> 更新：2026-12-05。Graft 是自研实现（`core/` Rust + `app/` Swift），
> 仓库内不含任何第三方运行时源码。本文说明 Graft 自身的地址空间设计。

## 结论

**Graft 不需要 `extended-virtual-addressing`（EVA），也不需要 `increased-memory-limit`（IML）。**
这不是"退而求其次"，而是架构选择的结果——Graft 在用户态重建 Linux ABI，
不启动 Linux 内核，因此不需要一块固定的大内核窗口。

## 原因

| 维度 | 需要 EVA 的方案 | Graft |
|---|---|---|
| 地址空间布局 | 固定 48 GiB 内核窗口，装在 14 GiB 签名 envelope 内 | 用户态 VMA（48-bit），按需 `mmap` |
| 客体内存 | 整机 RAM 预算（512 MiB 起，64 MiB 步进） | 客体进程各自的 VMA，无整机预算 |
| 内核 | 启动真实 Linux 内核（UML） | **不启动内核**，syscall 在用户态分派 |
| 签名要求 | 需 EVA / IML entitlement | entitlements 里两个都没有 |

关键差别在第二行：需要 EVA 的方案要把**整个客体系统**塞进一块连续窗口，
所以窗口大小直接决定能不能启动；Graft 的客体是普通用户态进程，
每个进程的 VMA 各自向 iOS 申请，iOS 只需要"能放得下这个进程"。

## 对交付的实际影响

1. **企业证书可签**。EVA 与 IML 都不是企业证书能签出的 entitlement，
   依赖它们的方案在企业证书下会拿到 0 MiB 地址空间。Graft 不受影响。
2. **`app/Graft/Graft.entitlements` 保持无 EVA / IML**，只有 `get-task-allow`
   与 app group。这是有意的，不是遗漏。
3. **A11 / iOS 16 覆盖不受内存模型拖累**。老设备的地址空间比新机更紧，
   但 Graft 的需求是"单个客体进程的 VMA"，不是"48 GiB 连续窗口"。

## 仍然存在的约束（与 EVA 无关）

- 客体总内存仍受设备物理内存与 iOS jetsam 限制；这不是 entitlement 能解决的。
- AOT 是地基：企业证书下没有 JIT 授权，热点代码必须靠构建期编入签名 `__TEXT`
  的 AOT 单元，解释器兜底保证正确性。
- 多核 SMP 尚未实现（见 [ROADMAP.md](../ROADMAP.md) M6）。

## 运行时页存储（M4）

`core/src/mem.rs` 的 `Memory` 是解释器实际使用的地址空间：

- 4 KB 稀疏页，按 guest 虚拟地址索引；与宿主 16 KB 页的错位留给后续映射层。
- 每页带 `Prot`（READ / WRITE / EXEC），`fetch_u32` 要求 EXEC，数据页不能当代码执行。
- ELF 段先以 RW 映射、应用 loader 侧修正后再 `protect` 到最终 `p_flags`。
- `brk` 在映像之后预留 1 MiB 并按页增长；`mmap` 当前只支持匿名私有映射，文件后端明确返回 `ENODEV`，不会拿零页冒充文件内容。

这是“用户态重建 ABI”的一部分，不依赖 EVA / IML，也不启动 Linux 内核。

## 验证方式

`app/Graft/Graft.entitlements` 里不应出现 `com.apple.developer.kernel.extended-virtual-addressing`
或 `com.apple.developer.kernel.increased-memory-limit`。CI 构建出的 IPA 可用
`codesign -d --entitlements - Payload/Graft.app` 复核。
