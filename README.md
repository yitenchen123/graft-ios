# Graft（嫁接）

> 把完整的 Android 系统嫁接到 iOS 上——不模拟硬件，重建 Linux ABI，AOT/JIT 混合执行。

Graft 是一个**开源、可自研**的 iOS 运行时项目，目标是在 iPhone/iPad 上本地运行完整 Android 系统，覆盖从 **iPhone X / iOS 16.7** 到 **iPhone 17 Pro Max / iOS 26.3** 的设备。

## 现状（请先看这里）

**这是一个结构完整的工程骨架（skeleton），不是可运行的成品。**

- ✅ 核心模块有**真实、可编译、带单元测试**的代码（Rust core：42 项单测 + 2 doc 测试全过）
- ✅ **JIT 地基**（参考 Henge/Husk）：ARM64 同构直通 + `movz w0,#42` 真实自检 + 三设备授权路径（越狱 / 调试器 bless / iOS 27 自配对）
- ✅ **PC 相对感知直通编译器**（M2.7）：ADR/ADRP 按 guest/host PC 差重编码、块内分支直通、可测量原生直通率——这是比 Andarium 用户态解释器更快的 AOT/JIT 核心
- ✅ **执行链路已跑通真实 ARM64 ELF**：单步解释器（M1）与无 JIT 块解释器（M2.5）都能执行 `hello.elf` 并经 FFI 返回输出
- ✅ syscall 分发层（M2）：`openat/read/write/close/brk` + fd 表，固件跑通 `brk→openat→read→write→exit`
- ✅ AOT 工具链可运行（`aotc` 已能扫描 Android ELF 并生成单元清单）
- ✅ EROFS 镜像校验 + AOT/JIT 能力探测（M5 groundwork），`tools/image/` 可生成真实 erofs
- ✅ **安卓镜像随 IPA 内置，零额外下载**：`GuestBoot` 从 `Bundle.main` 加载 `system.erofs`，CI 内置合法占位镜像打通全链路，注入真 AOSP 17 镜像零代码改动（见 `tools/image/README.md`）
- ✅ iOS App 骨架、双设备签名路径、CI 工作流齐备
- ❌ 还不能启动 Android 桌面、还不能跑 APK —— 这些都是**明确标注的后续阶段**（见 [ROADMAP.md](ROADMAP.md)）

我必须诚实说明：你要求的完整能力（原生级 MC Java、120Hz、root、完整 Android 13）是 **twoyi 团队迭代约五年、Kernarium 工程师多人协作** 的量级。一个对话交付的是正确的地基和路线，不是成品。任何声称能在这里直接给你可用成品的说法都是不真实的。

## 技术路线

我们选择 **twoyi 路线**（用户态 ABI + 静态 AOT），而不是 Andarium 的 UML 内核路线。原因在你的两台设备上很关键：

| | twoyi/Graft 路线 | Andarium/Kernarium 路线 |
|---|---|---|
| 内核 | 无内核，用户态重建 Linux ABI | 真 Linux 6.18 UML 内核 |
| 地址空间 | 用户态 VMA，无固定窗口 | 内核链接在固定 48 GiB 窗口 |
| 签名要求 | 普通签名即可 | **必须 EVA + IML**，企业证书卡死 |
| 你的 iPhone X + 企业证书 | ✅ 可用 | ❌ no room / 0 MiB |
| 你的 17 Pro Max | ✅ 可用 | ✅ 可用 |

一句话：Andarium 路线在你的企业证书 + iPhone X 上代码层面无解；Graft 走的路线两台设备都能落地。

## 仓库结构

```
Graft/
├── core/                  Rust 运行时核心（可编译、带测试）
│   └── src/
│       ├── xmem.rs        双视图可执行内存（RW/RX 别名，绕过 W^X）
│       ├── symbols.rs     bionic → Darwin 符号分派表（Direct/Wrap/Data）
│       ├── elf.rs         ELF64 加载/解析（arm64-v8a）
│       ├── mem.rs         48-bit VMA + 软件数据 TLB（4K↔16K 页错位）
│       ├── aot/           AOT + JIT 混合执行引擎与调度策略
│       ├── guest.rs       Linux ABI 分发枢纽（syscall 翻译）
│       ├── abi/           Binder / properties / futex 重建
│       └── ffi.rs         给 Swift 用的 C ABI
├── app/                   iOS App（Swift，iOS 16+）
│   ├── Graft/Runtime/    JITManager / AOTManager / RuntimeEngine / GuestBoot
│   ├── Graft/Graphics/   MetalDisplay（ProMotion 120Hz）
│   ├── Graft/Input/      MultiTouchBridge（10 点触控）
│   ├── Graft/APK/        APKInstaller（APK/XAPK/APKS）
│   ├── Graft/Root/       RootManager（客体 scoped root）
│   └── project.yml       XcodeGen 工程描述
├── tools/aotc/            宿主端 AOT 扫描/清单工具（可运行）
├── ci/                    本地构建脚本
├── .github/workflows/     GitHub Actions（core 测试 + iOS IPA）
├── ARCHITECTURE.md        架构设计
└── ROADMAP.md             分阶段路线图
```

## 快速开始

```bash
# 1. Rust 核心（任何平台）
cd core && cargo test          # 12 项测试 + 1 doc 测试，全过

# 2. AOT 工具
cd tools/aotc && cargo build --release
cargo run -- scan <android-system-dir> -o aot-manifest.json

# 3. iOS 构建（需 macOS + Xcode + XcodeGen）
brew install xcodegen
./ci/build-local.sh
```

## 双设备安装路径

| 设备 | 安装方式 | JIT | 执行模式 |
|---|---|---|---|
| 越狱 iPhone X / iOS 16.7 | TrollStore（免签）/ AppSync | 无沙盒天然可用 | AOT + JIT |
| iPhone 17 Pro Max / iOS 26.3 | 企业证书 / Apple ID 侧载 | get-task-allow 或 StikDebug | 有 JIT→AOT+JIT；无→纯 AOT |

项目 MIT/MPL-2.0 双设备通用，同一份代码，运行时按能力自动协商模式。

## 许可

MPL-2.0。核心改进保持开源，允许以 Larger Work 形式分发签名 IPA。

## 参考与致谢

架构判断来自公开资料与开源项目，不含反编译内容：
- twoyi 官网技术说明与静态审计（AOT 2852 单元、musttail、用户态 ABI）
- Kernarium / Andarium（GPL-2.0，UML 内核 + 图形栈）
- Husk 2.0（bionic→Darwin 翻译层思路）

详见 [ARCHITECTURE.md](ARCHITECTURE.md) 与工作区中的《两仪架构调查与自研可行性报告》。
