# 内存与 EVA：上游实测结论（参考）

> 调研日期：2026-12-02。来源：上游 `imxieyi/Kernarium` 12-01 提交、fork `yitenchen123/Kernarium` 源码、11-27 用户真机实测。
>
> **定位（2026-12-04）**：Graft 走自研线，不使用上游内核；本文保留是因为它的结论对自研线同样成立——
> 企业证书签不了 `extended-virtual-addressing` / `increased-memory-limit`，所以客体内存预算必须按**无 EVA** 设计。

## 1. 推翻旧结论

旧结论（11-27）：「EVA 是硬门槛，企业证书无 EVA → 地址空间测出 0 MiB → no room，代码无解」。

**该结论已被两件事推翻：**

1. **上游 12-01 官方让 EVA 变成可选**（`andarium/eva-optional` 分支合并）：
   - `d2a96d6029` — Merge andarium/eva-optional: Extended Virtual Addressing is optional
   - `59af6ac55c` — platform: EVA is missing only where no guest fits（改 `os_process_entitlements.hpp`、`guest_memory_budget.hpp`、`KernariumRuntimeLoader.mm`）
   - `a9d0c43c79` — docs: the README says Android runs without extended addressing
   - `1a20417911` — andarium: capability card follows what the address space holds

2. **合并提交里有一手实测**：
   > "A virtual machine of **1984 MiB with JIT started and ran without either capability** on an **iPad mini** and an **iPhone 15 Pro Max**."

   即：无 EVA、无 IML，1984 MiB 虚拟机在 iPhone 15 Pro Max 上成功启动运行。17 Pro Max（12GB）地址空间更宽松，理论上更容易。

## 2. EVA 机制的正确理解

- `guest_memory_budget.hpp`：guest RAM 512 MiB 起，64 MiB 步进；设备窗口上限 9152 MiB，装在 14 GiB 签名 envelope 内（link 48 GiB → ceiling 62 GiB）。
- `native_kernel_layout.cpp`：iOS 窗口用 `WindowPlacement::anywhere`——先试 48 GiB，系统不给就 `mmap` 让系统找能放下的地方；`load_bias = start - link_address` 支持把内核重定位到任意窗口。
- 新逻辑（`59af6ac5`）：**只有当测得地址空间连一个最小 guest 都放不下时，EVA 才算缺失**；有限但能容纳 guest 的空间，无论签名声明如何，都算"不适用"。

## 3. 上周五 0 MiB 的原因（重新定性）

11-27 实测 `Andarium 1.1 / 企业证书 / 6 vCPUs / 0 MiB / no room`：
- 当时是 Andarium **1.1**（上游 release `20261121-los24-r29`），**早于 12-01 的 eva-optional 改动**。
- 6 vCPU 时每核占更多地址空间，加上旧版检测逻辑把"有限地址空间"直接判为 EVA 缺失 → bound=0。
- 结论：不是"企业证书永远进不了"，而是**旧版本 + 旧检测逻辑**的组合。升级到含 eva-optional 的版本（Andarium 1.2 / 上游 12-01 内核）后，无 EVA 启动有新证据。

## 4. 当前阻塞（与代码无关，必须用户侧解决）

| 阻塞项 | 状态 | 说明 |
|---|---|---|
| 企业证书三件套（p12 + 密码 + mobileprovision） | ❌ 未提供 | 无此无法签名出可装 IPA；物理阻塞 |
| self-hosted `xcode-27` runner | ❌ fork 上 0 个 | `build-ios26.yml` 用 `runs-on: xcode-27`，fork 无此 runner，触发 CI 会卡 waiting |
| fork 同步 | ⚠️ 落后 2116 提交 | fork `57735b0`(11-20) vs 上游 `66be6ae`(12-01)，分叉 18 提交（iOS26 部署目标 + CI 调试），官方 sync API 报 409 冲突 |

## 5. 下一步（按依赖顺序）

1. **同步 fork**：把 fork 更新到上游 `66be6ae`，拿到 eva-optional 无 EVA 能力；保留用户 18 个提交里的 `build-ios26.yml`（CI 出包唯一自动化路径）。因官方 sync 报冲突，需手动 merge 或用上游树做 merge commit。
2. **更新 release_tag**：CI 默认 `1.0b15-release`（内核 `android-6.18-arm64-4k-20261117`），改为更新的 release（如 `lineage24-...-20261201-los24-r33`，与 eva-optional 同期）。
3. **接企业证书签名**：CI 增加 enterprise channel 用 secrets 重签（无 EVA entitlement），产出可装 IPA。
4. **真机验证**：iPhone 17 Pro Max / iOS 26.3 企业证书签名，测无 EVA 能否启动 Android 17（LineageOS 24）。

## 6. Graft 的独立性

Graft 自研引擎按 ARCHITECTURE.md 第 110 行用**用户态 VMA（48-bit）**，不建 48 GiB 固定内核窗口，**根本不需要 EVA**。这条线不受 EVA 问题影响，但也未到能进桌面（当前 M2.8，终点 M6）。
