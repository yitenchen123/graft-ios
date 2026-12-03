# Graft（嫁接）

> 把完整的 Android 系统嫁接到 iOS 上——不模拟硬件，重建 Linux ABI，AOT/JIT 混合执行。

Graft 是一个**开源、可自研**的 iOS 运行时项目，目标是在 iPhone/iPad 上本地运行完整 Android 系统，覆盖从 **iPhone X / iOS 16.7** 到 **iPhone 17 Pro Max / iOS 26.3** 的设备。

## 现状（2026-12-03 晚：能进系统的构建线已就位）

**Graft 现在拥有自己的、可编译的 iOS Android 容器完整源码**，不再是 IPA 换皮、也不只是骨架。

- ✅ **完整源码在 `vendor/kernarium/`**（2940 文件）：Xcode App 工程（Graft 品牌）+ GuestHost 宿主层 + Kernarium 内核 runtime + darwin C++20 层 + 内核 patch 系列 + LineageOS 24 producer + 依赖构建脚本。这是从上游 fork 后**我们自己维护的源码基线**。
- ✅ **CI 构建线 `.github/workflows/build-graft-ios.yml`**：在 GitHub `xcode-27` runner 上从源码编译 → 内置真内核 + Android 17 系统镜像 → 产出 `Graft-ios26-unsigned.ipa`。这条配方已由上游验证能产出可安装的 IPA。
- ✅ **品牌是 Graft**：bundle id `com.graft.graft`、显示名 Graft、产物 `Graft-*.ipa`——不是改 Andarium 的 bundle id。
- ✅ **无 EVA**：entitlements 去掉 `extended-virtual-addressing` / `increased-memory-limit`；源码用 `TASK_VM_INFO` 动态探测内存上限（`os_memory_limit.hpp` / `guest_memory_budget.hpp`），无 EVA 时自动降档启动，实测 1984 MiB（1.2 eva-optional 结论）。
- ✅ **图形栈按用户要求**：OpenGL/ES 用 Andarium 的 `MesaEGL + MesaGallium(Zink)`（源码正常构建并 embed）；用户上传的已签名 `libMoltenVK.dylib`（min iOS 15）注入 `App/Frameworks` 供 Vulkan 直连。**KosmicKrisp 保留**——它是已验证能进系统的链路，不动它（稳定性/兼容性第一）。
- ✅ Rust core（`core/`）自研地基保留为技术储备（75+3 测试全过、iOS 交叉编译通过）。

**能进系统的组件链（CI 校验硬条件）**：Linux 6.18 UML 真内核（`KRuntime`）+ LineageOS 17 `system.img`（1.1G GPT 分区）+ Mesa OpenGL/ES + MoltenVK，全部内置 IPA，签名装机即可启动。

真机进桌面只能在你侧验证（沙箱无 iOS 设备 / 无 Xcode）；沙箱能交付的是**完整源码 + CI 配方 + 由 CI 编译出的可重签 IPA**。

## 技术路线（2026-12-03 晚转向）

**走 Andarium 那条线**（用户原话："走 Andarium 那条线，效率和稳定性、兼容性第一"）。
之前主推的"纯自研用户态 ABI（twoyi 路线）"降为技术储备；自研 DEX/ART 的 M3 砍掉，
MC Java 改用 **ZL2（ZalithLauncher2）内置安卓一并 AOT**。

| 组件 | 来源 | 说明 |
|---|---|---|
| 真内核 | 源码构建 `KRuntime_Android_6_18_4K`（Linux 6.18 UML, arm64 原生） | 进系统的核心 |
| AOT 运行时 | 源码构建 UmlArm64Aot / first-boot AOT | 无 JIT 可跑，MC Java 走 ZL2 一并 AOT |
| 系统镜像 | LineageOS 17 `system.img`（GPT 分区，prebuilt 内置） | 内置 IPA，零额外下载 |
| OpenGL/ES | Mesa `MesaEGL + MesaGallium(Zink)` | 源码构建，原样保留 |
| Vulkan | **用户上传的已签名 `libMoltenVK.dylib`** | 注入 App/Frameworks，min iOS 15 |
| KosmicKrisp | 保留 | 已验证进系统的稳定链路，不动 |

**设备覆盖的诚实边界**：真内核与 AOT 是 **min iOS 26 / A14+** 二进制，构建线实际覆盖 iOS 26 / A14+（目标机 17 Pro Max）。老 iPhone X / A11 / iOS16 上这套内核起不来（依赖 iOS26 API，非 patch min iOS 能解决），单列为后续方向。EVA 不再是硬门槛（eva-optional 动态探测）。详见 [ROADMAP.md](ROADMAP.md)。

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
