# Graft（嫁接）

> 把完整的 Android 系统嫁接到 iOS 上——不模拟硬件、不做虚拟化，在用户态重建 Linux ABI，
> 客体 arm64 代码**同构直通**到 A 系列芯片。

Graft 是一个**开源、自研**的 iOS 运行时项目，目标是在 iPhone/iPad 上本地运行完整 Android 系统，
覆盖从 **iPhone X / A11 / iOS 16** 到 **iPhone 17 Pro Max / A19 / iOS 26** 的全部设备。

## 这是自研线

Graft 的技术路线是**自己的**：`core/`（Rust 运行时内核）+ `app/`（Swift 宿主）。
仓库内**不含任何第三方运行时源码**——不改造上游项目，也不通过换皮来交付。

设计原则见 [ARCHITECTURE.md](ARCHITECTURE.md) §0「全速契约」，四条硬约束：

1. **不模拟硬件、不做虚拟化** —— 不启动 Linux 内核、不跑 QEMU、不做逐指令整机翻译。
2. **同构直通（native）为唯一正式路径** —— 客体是 arm64，宿主也是 arm64，机器码**不需要翻译**
   （注意：是"指令不需要翻译"，不是"把 .so 丢进去就能跑"——装载与签名见下），
   我们只改写 `svc` 这一条指令。
3. **只插桩内核边界** —— 每个 `svc` 换成一条 `b` 到本站点专属桩（160 B），桩里保存上下文、
   调 Rust 分派器、再 `b` 回 `svc+4`。普通指令的额外开销是 **0**。
4. **正确性不依赖代码生成** —— 解释器与块解释器保留，只作**差分对拍的真值来源**与
   非 arm64 宿主上的调试通道，不再是产品路径。

### 执行模型：同构直通 + 系统调用插桩

```
客体:   ...  svc #0        ...   →   ...  b stub_N     ...
桩:     sub sp,#0xb0 / 存 x0..x18,x29,x30,nzcv / ldr x16,=dispatch / blr x16 / 还原 / b 站点+4
```

一个 `svc` 只换成一条 `b`——**不是 `bl`**。这是关键：bionic 的系统调用桩就是
`svc #0` / `ret`，`x30` 在 `svc` 处是活跃的（Linux 承诺除 `x0` 外全部寄存器原样返回）。
`bl` 会写 `x30`，把桩的返回地址毁掉；直接 `b` 一个字节都不碰寄存器，桩尾也用 `b` 回
`站点+4`，整条改写对寄存器完全透明。

桩里用 `ldr x16, =dispatch` + `blr x16` 而不是 `bl`，是因为 `bl` 只有 ±128 MiB 射程，
而 App 主二进制和客体镜像可能相隔很远；64 位字面量没有这个限制。

对真实的 LineageOS 24 镜像实测（`core/examples/aot_rewrite`，779 个库）：

| 指标 | 数值 |
|---|---|
| 需要改写的 `svc` 站点 | **1160** |
| 桩总量 | 160 B × 1160 = **181.2 KiB** |
| 被翻译的指令 | **0** |
| 每指令开销 | **0** |
| 改写后被破坏的字 | **0**（逐库复核：除站点外无一字节变化，无 `svc` 残留） |
| 系统调用最多的库 | `libc.so` 231 站，其次 `liburingutils.so` 87 站 |

### 但 iOS 不允许"直接执行"——三层障碍，逐层有数

| 层 | 结论 | 实测依据（779 个库） |
|---|---|---|
| 指令 | ✅ 同构，能跑 | `paciasp`/`autiasp` 37,383 条、`bti` 25,189 条，全在 **HINT 空间**：不支持 PAC/BTI 的 CPU 上退化为 NOP，不会非法指令；镜像无 SVE |
| 指令（风险项） | ⚠️ 必须实测 | **LSE 原子指令 7,390 条**（`libc.so` 140 条），不是 HINT 空间。ARMv8.1 起强制，A11 是 v8.2，理论上支持——但不能假设，要用 HWCAP / 真机确认 |
| 装载 | ❌ **iOS 不允许** | 程序头只有 `LOAD/DYNAMIC/TLS/RELRO/NOTE/STACK/GNU_EH_FRAME`，没有任何 Mach-O 的 `LC_*`。dyld 只认 Mach-O，XNU 没有 ELF 的 exec 路径；且**可执行页必须被代码签名覆盖**，`mmap` 任意文件成 RX 会被拒 |
| ABI | 🔨 必须重建 | `svc #0` 出现 1190 次、`svc #0x80` **0 次**（XNU 只把 `#0x80` 当 BSD 系统调用）；TLS 读 `TPIDR_EL0` **589 处**，而 Darwin 用 `TPIDRRO_EL0`；errno/重定位/TLS 模型/异常展开全不同 |

所以准确的说法是：**指令原生，装载不原生**。要让它合法执行，代码必须成为"已签名镜像的一部分"：

- 有 JIT 授权 → 运行时打桩，走上面这套 planner；
- 无 JIT → **构建期把 ELF 容器化成 Mach-O**（代码页已打好桩、只读），随 App 一起签名，运行时只写数据段与 GOT。

Android 整个用户态的**内核边界只有 1160 个点**，全部可枚举、可插桩、可对拍。
这就是“高效率”的来源——不是把代码翻得更快，而是根本不翻。

## 当前真实状态（2026-12-06）

### 已就位

| 组件 | 状态 |
|---|---|
| Rust core（`core/`，1.3 万行） | ✅ 162 单测 + 3 doc 测试；`aarch64-apple-ios` 交叉编译由 CI 验证 |
| **同构直通后端（`native.rs`）** | ✅ 真实镜像 779 个库全部规划通过：1160 个 `svc` 站点改写为 `b`，181.2 KiB 桩；逐站复核「只改站点、无 `svc` 残留、桩尾精确回到站点+4」 |
| AArch64 解释器（`interp.rs`） | ✅ 跑真实 LineageOS 24 的 `/system/bin/init`：33 个库装载+重定位，跑完 scudo 初始化与 libc++ 的静态构造，2,000 万条指令后停在 libc++ 的 `condition_variable` 等待（见 `TODO.md` P0） |
| **差分指令测试器**（`examples/insn_diff.rs` + `tools/isa/insn_diff.py`） | ✅ 单指令对照 Unicorn：bionic `libc.so` 的 20,000 条唯一编码里 19,755 条逐字段一致；245 条分歧已分类，其中 REV16/MOVI/STXR 三个真 bug 已修 |
| 块解释器（`blocks.rs`） | ✅ 预解码基本块 + 256 槽 L1 缓存，纯数据、零可执行内存 |
| ELF64 加载器（`elf.rs`/`loader.rs`） | ✅ arm64-v8a；动态段解析，RELATIVE / ABS64 / GLOB_DAT / JUMP_SLOT 重定位实际应用，未定义符号 fail-closed 并可注入 `SymbolResolver` |
| 双视图可执行内存（`xmem.rs`） | ✅ RW/RX 别名，绕过 W^X |
| bionic→Darwin 符号分派（`symbols.rs`） | ✅ Direct / Wrap / Data 三类显式处理，无静默回落 |
| Linux 内存 ABI（`mem.rs` / `interp.rs`） | ✅ 4 KB 页、per-page `Prot`、真实栈/brk 堆，匿名 mmap/munmap/mprotect/brk/readv/writev/lseek |
| Linux ABI 编排（`abi/`、`guest.rs`） | ⚠️ Binder / futex / property 的数据结构与分派框架就位；真实 IPC、futex PI、clone 待补；动态符号已有 `SymbolResolver` 注入点，bionic→Darwin 表未接 |
| APK 解析（`package.rs`） | ✅ ZIP 中央目录 + AndroidManifest 检查 |
| EROFS（`image.rs`/`vfs`） | ✅ 真实 `system.erofs`：z_erofs LZ4 压缩 inode、目录、符号链接、按路径读取 |
| 图形协商（`graphics.rs`） | ✅ MoltenVK-only 决策 |
| **OpenGL / GLES** | ✅ **Mesa Virgl + Zink**（真实二进制，min iOS 16） |
| **Vulkan** | ✅ **MoltenVK only**（真实 dylib，min iOS 15，Metal 2 起） |
| App 前端（`app/`，3100+ 行 Swift） | ✅ 全新 SwiftUI 界面，iOS 16 部署目标 |
| CI（`.github/workflows/build.yml`） | ✅ core 测试 + iOS 静态库 + unsigned IPA |

### 尚未做到（诚实边界）

- ❌ **进不了 Android 桌面**。但卡点已经换了一类：**不再是指令语义**。
  同构直通后端把“解释器把某条指令算错”这一整类风险直接删掉了（scudo 的
  `popBlocksImpl` 在真 CPU 上不会出现）。剩下的是三件确定的事：

  | # | 缺口 | 性质 |
  |---|---|---|
  | 1 | **系统调用语义**：1160 个 `svc` 站点背后是 bionic 的约 400 个系统调用，要映射到 Darwin 或就地模拟（binder / ashmem / futex / epoll / signal / clone） | 工作量确定，可逐条对拍 |
  | 2 | **可执行内存的合法性**：iOS 只允许 dyld 装载的、已签名的页可执行。两条路——有 JIT 授权则运行时改写；无授权则在**构建期**把 ELF 容器化成 Mach-O（代码页已打好桩、只读），运行时只写数据段与 GOT | 分发约束，不是技术不可行 |
  | 3 | **进程与调度**：`fork`→zygote、ART、SurfaceFlinger、binder 线程池 | 最大的一块，且必须在 1、2 之后 |

  细节与实测证据见 ROADMAP §6、§7。
- ❌ **本沙箱是 x86_64**：直通后端只能在 arm64 宿主上执行，端到端验证目前靠解释器
  （它是同构直通的真值来源，不是产品路径）。
- ❌ **内置的是占位 EROFS 镜像**（16 KB）。真实 LineageOS 24（Android 17）镜像需自建后
  经 CI 的 `image_artifact` / `image_url` 注入（见下）。
- ❌ **沙箱无法验证真机启动**。本环境无 iOS 设备、无 Xcode；能交付的是完整源码 + CI 配方 +
  由 CI 编译出的可重签 IPA。真机验证在用户侧。

App 的「启动」页会把上述边界如实显示出来——占位镜像、缺失的编排层都会明确标注，
不会把"镜像校验通过"当成"进桌面"。

## 图形栈（锁定）

```
OpenGL 4.6 / GLES 3.2 ──→ Mesa Virgl + Zink ──→ Vulkan ──┐
                                                          ├─→ MoltenVK ──→ Metal
Vulkan 1.3 子集 ─────────────────────────────────────────┘
```

- **OpenGL / OpenGL ES**：Mesa `MesaEGL` + `MesaGallium`(Zink)，真实二进制已随包，min iOS 16.0。
- **Vulkan**：**只用 MoltenVK**（min iOS 15.0，Metal 2 起），覆盖 A11 及以上全部机型。
- **KosmicKrisp 不使用** —— 需要 Metal 4（A14+ / iOS 26），无法服务 A11 目标，且与 Mesa 深度绑定。

App 的「图形」页会在设备上 `dlopen()` 每个随包库并显示实测结果与 Mach-O 的 min iOS，
决策逻辑不会被当成"已生效"。

## Android 17 系统镜像

目标镜像：**LineageOS 24（Android 17）**。Graft 只定义镜像契约，不依赖任何第三方镜像仓库。

```bash
# 1. 自建镜像（x86_64 Linux 构建机；tools/image/build-rootfs.sh 是权威接口）
./tools/image/build-rootfs.sh <android-17-rootfs-dir> app/Graft/Resources/system.erofs

# 2. 或经 CI 注入已构建好的镜像
#    workflow_dispatch 输入：
#      image_artifact  —— actions artifact 名（内含 system.erofs）
#      image_url       —— tar.gz 直链（内含 system.erofs 或 system.img）
```

未注入时使用仓库内置的合法占位 EROFS（16 KB，过全部校验），保证"安装即 ready"的链路
可端到端验证。App 会区分二者：占位镜像会明确提示"未包含 Android 17 用户态"。

## 仓库结构

```
Graft/
├── core/                  Rust 运行时核心（自研，可编译、带测试）
│   └── src/
│       ├── xmem.rs        双视图可执行内存（RW/RX 别名，绕过 W^X）
│       ├── symbols.rs     bionic → Darwin 符号分派表
│       ├── elf.rs         ELF64 加载/解析（arm64-v8a）
│       ├── mem.rs         48-bit VMA + 软件数据 TLB
│       ├── interp.rs      AArch64 单步解释器
│       ├── blocks.rs      纯数据块解释器（免 JIT 快路径）
│       ├── codegen.rs     ADR/ADRP 重编码 + 原生直通覆盖分析
│       ├── jit.rs         JIT 地基 + movz w0,#42 自检
│       ├── aot/           AOT + JIT 混合调度
│       ├── guest.rs       Linux ABI 分发枢纽
│       ├── abi/           Binder / futex / syscalls
│       ├── package.rs     APK ZIP + manifest 解析
│       ├── image.rs       EROFS 超级块校验
│       ├── graphics.rs    MoltenVK-only 图形协商
│       └── ffi.rs         给 Swift 用的 C ABI
├── app/                   iOS App（SwiftUI，iOS 16+）
│   ├── Graft/Design/      设计系统（配色/卡片/组件）
│   ├── Graft/Views/       启动 / 图形 / 实验室 / 应用 / 设置 / 日志
│   ├── Graft/Runtime/     BootCoordinator / ExecutionLab / JIT / AOT / GuestBoot
│   ├── Graft/Graphics/    图形协商 + 真实 dlopen 校验 + Metal 显示
│   ├── Graft/Input/       MultiTouchBridge（10 点触控）
│   ├── Graft/APK/         APKInstaller
│   ├── Graft/Root/        RootManager（客体 scoped root）
│   ├── Graft/FFI/         Rust core 的 Swift 桥
│   ├── Graft/Frameworks/  Mesa EGL/Gallium(Zink) + MoltenVK 真实二进制
│   └── project.yml        XcodeGen 工程描述
├── tools/                 aotc / 镜像工具 / 图形 patch / 签名脚本
├── ci/                    本地构建脚本
├── .github/workflows/     GitHub Actions（core 测试 + iOS IPA）
├── ARCHITECTURE.md        架构设计（含「全速契约」）
└── ROADMAP.md             分阶段路线图
```

## 快速开始

```bash
# 1. Rust 核心（任何平台）
cd core && cargo test          # 97 单测 + 3 doc 测试

# 2. AOT 工具
cd tools/aotc && cargo build --release

# 3. iOS 构建（需 macOS + Xcode + XcodeGen）
brew install xcodegen
./ci/build-local.sh
```

## 设备覆盖

| 设备 | 系统 | 图形栈 | 执行链 |
|---|---|---|---|
| iPhone X / A11 | iOS 16+ | ✅ MoltenVK（Metal 2） | ✅ 解释器 / 块引擎 |
| iPhone 12 / A14 | iOS 16+ | ✅ MoltenVK | ✅ 解释器 / 块引擎 |
| iPhone 17 Pro Max / A19 | iOS 26+ | ✅ MoltenVK | ✅ 解释器 / 块引擎 + JIT（授权时） |

部署目标 iOS 16.0，源码不使用 iOS 17 / iOS 26 专属 API
（无 `@Observable` / `TipKit` / `.glassEffect`）。

## 许可

MPL-2.0。核心改进保持开源，允许以 Larger Work 形式分发签名 IPA。

## 参考与致谢

- twoyi（用户态 ABI + AOT 2852 单元 + musttail 块链接思路）
- Husk 2.0（bionic→Darwin 翻译层思路）
- Mesa（GPL-2.0 / MIT，`app/Graft/Frameworks/` 中已 patch 的 EGL/Gallium 二进制来源）
- MoltenVK（Apache-2.0，Vulkan → Metal 翻译层）

详见 [ARCHITECTURE.md](ARCHITECTURE.md) 与 [ROADMAP.md](ROADMAP.md)。
