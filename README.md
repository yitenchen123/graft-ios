# Graft（嫁接）

> 在 iPhone 上本地运行完整 Android 17 —— 不模拟硬件、不做虚拟化，只在用户态重建 Linux ABI。

Graft 是一个**自研**的 iOS 运行时：客体 Android 用户态的 arm64 代码与 iPhone 同一指令集，
因此不做逐指令整机翻译、不启动 Linux 内核，而是把 Linux 的 syscall / bionic / Binder /
property / futex 在 Darwin 之上重建一遍，让客体代码**同构直通**到 A 系列芯片。

- 设备覆盖：**A11 / iOS 16（iPhone X）到 A19 Pro / iOS 26（17 Pro Max）**，同一份代码，按设备能力自动协商执行模式。
- 客体系统：**LineageOS 24（Android 17）** 的 `system.erofs`。
- 图形：**GL/GLES → Zink → MoltenVK → Metal**；**Vulkan → MoltenVK → Metal**。MoltenVK 走 Metal 2 起，所以 A11 / iOS 16 在覆盖范围内。
- 执行：**AOT 为地基**（无 JIT 授权也能跑），有 JIT 授权时只做热点叠加；解释器兜底保证正确性。

## 现状（2026-12-04，诚实版）

**已经能验证的**

- ✅ `core/`（Rust）80 项单测 + 3 项 doc 测试全过，`aarch64-apple-ios` 交叉编译通过：ELF64 加载、AArch64 解释器、块解释器（纯数据、免 JIT）、AOT/JIT 调度与代码生成地基、Linux ABI 分派（syscall / Binder / property / futex）、APK 检查、EROFS 校验。
- ✅ `app/`（SwiftUI，iOS 16 部署目标）全新前端：控制台（状态 / 客体屏幕 / 启动序列 / 指标 / 能力）、应用（导入 APK、清单与 arm64 库检查、暂存 `/data/app`、客体 root 授权）、设置（图形链路、执行引擎、系统镜像导入与恢复、客体 root）、诊断（执行自检、JIT、AOT 单元、运行日志）。
- ✅ 启动序列是**分阶段真实上报**的：定位镜像 → 校验 EROFS → 挂载 `/system` 与 overlay → 启动 init/zygote → 进入桌面。
- ✅ CI（`.github/workflows/build.yml`，`xcode-27`）产 unsigned IPA；签名在装机时做。

**还没做到的（不假装完成）**

- ❌ **客体 init / zygote 编排没有实现**：启动在第 4 阶段停下并如实报错，桌面进不去。core 有 ELF 加载、解释器和 ABI 分派，但没有把 Android 用户态拉起来的编排。
- ❌ 动态链接只解析到 `DT_NEEDED`/`DT_RELA`，**重定位与符号绑定尚未应用**——真实的 `libc.so` / `libart.so` 还跑不起来。
- ❌ 解释器只覆盖 M1/M2 指令子集；浮点/SIMD/原子与更多 syscall 待补。
- ❌ 图形只有链路与呈现表面，没有客体帧缓冲；输入事件尚未送进客体。
- ❌ IPA 内置的是**占位** `system.erofs`（16 KB，通过全部校验）；真实 LineageOS 24 镜像通过「设置 → 系统镜像 → 导入替换镜像」接入。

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
│       ├── interp.rs      单步解释器      ├── blocks.rs  块解释器
│       ├── codegen.rs     直通码生成与覆盖率
│       ├── guest.rs       Linux ABI 分发枢纽（syscall 翻译）
│       ├── abi/           Binder / properties / futex / syscalls
│       ├── package.rs     APK 检查（ZIP 中央目录 + AXML）
│       ├── image.rs       EROFS 超级块校验
│       └── ffi.rs         给 Swift 用的 C ABI
├── app/                   iOS App（SwiftUI，iOS 16+）
│   ├── Graft/Views/       控制台 / 应用 / 设置 / 诊断 / 客体屏幕 / 组件
│   ├── Graft/Runtime/     RuntimeEngine / GuestBoot / AOTManager / JITManager
│   ├── Graft/Graphics/    图形链路协商 + Metal 呈现表面
│   ├── Graft/Input/       MultiTouchBridge（10 点触控）
│   ├── Graft/APK/         AppLibrary / APKInstaller
│   ├── Graft/Root/        RootManager（客体 scoped root）
│   ├── Graft/Frameworks/  MesaEGL / MesaGallium(Zink) / MoltenVK
│   └── project.yml        XcodeGen 工程描述
├── tools/aotc/            宿主端 AOT 扫描/清单工具
├── tools/image/           客体镜像构建辅助
├── ci/                    本地构建脚本
├── .github/workflows/     CI（core 测试 + iOS IPA）
├── vendor/kernarium/      上游 Kernarium/Andarium 源码，**仅作参考**，不在产品构建里
├── ARCHITECTURE.md        架构设计
└── ROADMAP.md             分阶段路线图
```

## 快速开始

```bash
# 1. Rust 核心（任何平台）
cd core && cargo test

# 2. AOT 工具
cd tools/aotc && cargo build --release

# 3. iOS 构建（需 macOS + Xcode + XcodeGen）
brew install xcodegen
./ci/build-local.sh
```

## 双设备安装路径

| 设备 | 安装方式 | JIT | 执行模式 |
|---|---|---|---|
| 越狱 iPhone X / iOS 16.7 | TrollStore（免签）/ AppSync | 无沙盒天然可用 | AOT + JIT |
| iPhone 17 Pro Max / iOS 26.3 | 企业证书 / Apple ID 侧载 | get-task-allow 或 StikDebug | 有 JIT→AOT+JIT；无→纯 AOT |

同一份代码，运行时按能力自动协商模式；JIT 从不假设可用，靠 `movz w0,#42` 自检实证。

## 许可

MPL-2.0。核心改进保持开源，允许以 Larger Work 形式分发签名 IPA。

## 参考与致谢

架构判断来自公开资料与开源项目，不含反编译内容：

- twoyi 官网技术说明与静态审计（AOT 2852 单元、musttail、用户态 ABI）
- Husk 2.0（bionic→Darwin 翻译层思路）
- Mesa Zink / MoltenVK（GL/GLES → Vulkan → Metal）
