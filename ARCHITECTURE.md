# Graft 架构设计

## 0. 设计原则（全速契约）

> 这四条是硬约束，任何实现取舍不得违反。目标是**无虚拟化、近乎原生地跑完整 Android 17**，
> 覆盖 **A11 / iOS 16+（iPhone X）到 A19 Pro / iOS 26.3（17 Pro Max）**。

1. **不模拟硬件、不做虚拟化**：ARM64 Android 与 iPhone 共用同一指令集。不启动 Linux 内核（无 UML）、不跑 QEMU、不做逐指令整机翻译。只在用户态重建 Linux ABI（syscall / bionic / Binder / property / futex），客体 arm64 代码**同构直通**到 A 系列芯片，把硬件算力吃满。
2. **AOT 为地基，企业证书可跑**：完整能力必须能在**无 JIT 授权**（企业证书签名，无 `get-task-allow`）下运行——AOT 静态直通码在构建期编入签名 `__TEXT` 段，运行时零代码生成、零 JIT 权限依赖。`AOT-only` 是一等公民，不是降级。
3. **有 JIT 则 AOT+JIT**：调试器 bless / 越狱 / iOS 27 自配对授予 JIT 时，JIT 只做**热点叠加**（在 AOT 基线上进一步翻译热块），不是运行前提。自检（`movz w0,#42; ret`）真实通过才启用，绝不假设。
4. **正确性不依赖代码生成**：任何未被 AOT/JIT 覆盖的代码都落到解释器/块解释器，保证功能完整优先于速度。
5. **核心无平台依赖**：Rust core 只用 `std` 基础类型，能干净交叉编译到 `aarch64-apple-ios`。

### 0.1 榨干硬件性能的手段清单

按"尽可能接近原生"的目标逐项落实（✅ 已有 / 🔨 进行中 / ⬜ 计划）：

| 手段 | 作用 | 状态 |
|---|---|---|
| ADR/ADRP PC 相对重编码 + 固定地址窗口 | 让 ADR/分支可原生直通而非回退 | ✅ `codegen.rs` |
| AOT 静态直通码编入签名 `__TEXT` | 企业证书零 JIT 也能近乎原生跑 | 🔨 `aotc` 清单已通，翻译后端待接 |
| 热点 JIT（阈值触发） | 运行时把热块编成原生码 | 🔨 调度 `Engine::observe` 已通，执行待接 |
| 块链接（musttail 尾跳） | 消除块间 dispatch 循环开销 | 🔨 块引擎计数已通，原生尾跳待接 |
| inline TLB 访存直通 | LDR/STR 命中软件 TLB 时原生执行 | ⬜ M3 |
| ANGLE/MoltenVK → Metal 硬件图形 | GPU 加速，非软件光栅 | 🔨 App 骨架 |
| ProMotion 120Hz 跟随 | 高刷设备满帧 | 🔨 `MetalDisplay` |
| 多核 SMP | 线程并行 | ⬜ M3+ |
| A11 兼容（无 PAC 降级需求） | 覆盖 iPhone X | ✅ 同构直通天然兼容 |

## 1. 总体分层

```
┌──────────────────────────────────────────────────────┐
│  Android 应用（APK: DEX + arm64-v8a .so）              │
├──────────────────────────────────────────────────────┤
│  ART / Bionic / 系统库（客体用户态）                     │
├──────────┬───────────┬──────────────┬────────────────┤
│ 执行引擎  │ Linux ABI │ 图形栈        │ I/O HAL         │
│ AOT/JIT/ │ Binder/   │ ANGLE→MoltenVK│ camera/GPS/...  │
│ 解释器    │ prop/futex│ →Metal       │                 │
├──────────┴───────────┴──────────────┴────────────────┤
│  Graft core (Rust) — 用户态 Linux 内核接口              │
├──────────────────────────────────────────────────────┤
│  Darwin / XNU (iOS)                                    │
└──────────────────────────────────────────────────────┘
```

## 2. 执行子系统（`core/src/aot`, `xmem`, `elf`, `symbols`）

### 2.1 为什么 iOS 禁 JIT 的本质是 W^X + AMFI

iOS 要求内存页**要么可写、要么可执行**（W^X），且可执行页必须来自**已签名代码段**（AMFI）。第三方 App 运行时写出的机器码没有签名，即使绕过 W^X 也会被 AMFI 拦截。

### 2.2 三条执行路径

| 路径 | 时机 | 需要 JIT | 性能 | 实现 |
|---|---|---|---|---|
| AOT | 构建期翻译，编入签名 `__TEXT` | 否 | 接近原生 | `aotc` 选单元 → 翻译后端 → 静态链接 |
| JIT | 运行时翻译热点块 | 是 | 最高 | `xmem::DualView` 双视图内存 |
| 解释器 | 运行时逐块解释 | 否 | 较慢但通用 | 线程化块解释（`musttail` 块链接） |

`ExecutionMode::negotiate(jit_available, aot_units)` 按设备能力自动选择：
- 无 AOT 单元 → 解释器
- 有 AOT + JIT 可用 → AOT+JIT
- 有 AOT + 无 JIT → AOT-only

### 2.3 双视图内存（`xmem.rs`）

JIT 路径需要同一物理页的两个视图：
- **RW 视图**：翻译器写入机器码、做重定位
- **RX 视图**：`mach_vm_remap` 别名映射，CPU 从这里取指

关键策略（对齐 Husk）：内存**只分配、不释放**，避免 W^X 页翻转触发 AMFI。

### 2.4 bionic→Darwin 符号分派（`symbols.rs`）

Android 代码按 bionic 编译，绝不能静默回落到 Darwin 同名导出——结构体布局、errno、标志位、`pthread_mutex_t` 大小都不同。分三类显式处理：

- `Direct`：`strlen`/`memcpy`/`sin` 等 ABI 完全一致，直通
- `Wrap`：`open`/`mmap`/pthread 等有差异，走手写 shim
- `Data`：`__sF`/`environ`/栈保护 cookie 等全局对象，提供 bionic 形状存储

还有一个隐蔽差异：Android 从 `TPIDR_EL0` 读 TLS，Darwin 用 `TPIDRRO_EL0` 且会清零前者——需要在信号进入/返回时透明改存 TSD 槽。

## 3. Linux ABI 子系统（`core/src/abi`, `guest`, `mem`）

- **Binder**（`abi/binder.rs`）：用户态虚拟 Binder，替代内核驱动，打通 servicemanager/zygote/surfaceflinger。
- **Properties**（`guest.rs`）：直接构造 bionic 的 `prop_area`/`prop_bt` Trie 树并只读映射。
- **Futex**（`abi/futex.rs`）： userspace futex 字表 + 优先级继承，映射到 Darwin pthread condvar。
- **页级 GuestMemory + VMA/软件 TLB**（`mem.rs`）：运行时已是 4 KB 稀疏页 + per-page `Prot`（RW/RX/NX 真实生效）；48-bit VMA 与 16 KB host 页错位的软件 TLB 模型保留给后续映射层。

## 4. 图形与输入（App 层）

- **图形**：GLES/Vulkan → ANGLE → MoltenVK → Metal（`CAMetalLayer` + `IOSurface`）。`CADisplayLink` 跟随 ProMotion 最高 120Hz。
- **输入**：`MultiTouchBridge` 把 `UITouch` 映射为 Android `MotionEvent`，最多 10 点，坐标按客体分辨率缩放。
- **HAL 透传**：camera→AVFoundation、GNSS→CoreLocation、vibrator→CoreHaptics（后续阶段）。

## 5. 存储

`system.erofs` 只读镜像 + overlay 挂载 `/system`/`/vendor`/`/apex`。EROFS 零解压是秒级启动的关键。

## 6. 与同类方案的对应关系

Graft 是自研实现，仓库内不含第三方运行时源码。下表只用于说明设计取舍的来源。

| Graft 模块 | 同类思路参考 | Graft 的差异 |
|---|---|---|
| `aot/` | AOT 单元 + musttail 块链接 | AOT 为地基，不依赖 JIT 授权 |
| `xmem` + 解释器 | blocks/step 引擎 + 软件 TLB | 纯数据块解释器，零可执行内存 |
| `abi/binder|futex` | 运行时 vbinder / futex PI | 用户态重建，不启动 Linux 内核 |
| `MetalDisplay` | display.metal + MoltenVK | Vulkan 锁定 MoltenVK，覆盖 A11 |
| 用户态 VMA | 48-bit VMA | 不需要 EVA / 固定内核窗口 |

## 7. 已知限制（M2.6 完成后）

- **执行链路已通**：AArch64 解释器 (`interp.rs`) + ELF 加载器 (`loader.rs`) 能跑真实静态 ELF 并经 `graft_run_elf()` 返回 stdout，验收固件 `hello.elf` 输出 `hello\n`。
- **块解释器已通**（`blocks.rs`）：guest 代码预解码成基本块 + 256 槽 L1 缓存，纯数据、零可执行内存，免 JIT 设备可用；`graft_run_elf_block()` 回传命中统计。与单步解释器共用 `exec_one` 内核，语义零漂移。
- **方向修正**：iOS 是 ARM64，客体代码与宿主同指令集，不需要逐指令二进制翻译。原"binaryen DBT"方案已废弃；解释器/块解释器是正确性地基，AOT 仅作为性能叠加（构建期把代码编入签名 `__TEXT`）。
- 解释器当前覆盖 M1/M2 整数指令子集（含 ADD/SUB 寄存器），浮点/SIMD/原子待后续补齐。
- 内存 ABI 已从“平面 region”升级为 4 KB 稀疏页存储：per-page `Prot`、真实栈帧、按需增长的 brk 堆，以及 mmap/munmap/mprotect/readv/writev/lseek。文件后端 mmap 仍明确返回 `ENODEV`。
- **JIT 地基已接入**（`jit.rs`）：ARM64 同构直通 + Henge 式 `movz w0,#42` 自检（aarch64 host 上 RW→RX split 后真实调用，返回 42 才算可用）。三设备授权路径建模完成（越狱 / 调试器 bless / iOS 27 自配对），Swift `JITManager` 以自检为准。但仍只是地基：完整 DBT（访存 inline TLB、块链、PAC 降级、系统寄存器改写）未做，JIT 目前只覆盖纯计算直通块，ctrl-flow/访存/SVC 仍回退解释器。stock iOS 未授权时不会走执行路径。
- 动态段已解析（DT_NEEDED/DT_STRTAB/DT_SYMTAB/DT_RELA/DT_JMPREL）；`R_AARCH64_RELATIVE` / `ABS64` / `GLOB_DAT` / `JUMP_SLOT` 已在段 seal 前实际写入。未定义符号通过 `SymbolResolver` 注入，默认 `NoSymbols` fail-closed；bionic→Darwin 符号表尚未接入。
- 客体 rootfs（system.erofs）**随 IPA 内置**：`GuestBoot` 优先从 `Bundle.main` 读取，Documents 仅作可选替换。CI 默认内置 `tools/image/make_placeholder.py` 生成的合法占位 EROFS（16 KB，过全部校验）——安装即 ready、零额外下载。真实 LineageOS 24（Android 17）镜像由 `tools/image/build-rootfs.sh` 自建，覆盖 `app/Graft/Resources/system.erofs` 或经 CI 的 `image_artifact` / `image_url` 注入即可，零代码改动。GB 级镜像在侧载下可行已由同类项目验证。
- Binder/futex 目前是数据结构与分派框架；clone/futex/ioctl/epoll/signal 的具体 syscall 实现待补。
- 未做 DEX 验证与 binary XML 解码。

详见 [ROADMAP.md](ROADMAP.md)。
