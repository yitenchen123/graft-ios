# Graft 架构设计

## 0. 设计原则

1. **不模拟硬件**：ARM64 Android 与 iPhone 共用同一指令集，只需补齐"操作系统侧"的接口，不做逐指令整机模拟。
2. **AOT 为地基，JIT 为加速**：默认必须能在无 JIT 的 stock iOS 上运行；JIT 只是叠加优化。
3. **正确性不依赖代码生成**：任何未被 AOT/JIT 覆盖的代码都能落到解释器，保证功能完整优先于速度。
4. **核心无平台依赖**：Rust core 只用 `std` 基础类型，能干净交叉编译到 `aarch64-apple-ios`。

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
- **VMA + 软件 TLB**（`mem.rs`）：48-bit 客体地址空间，消化 4 KB 客体页与 16 KB 宿主页错位。

## 4. 图形与输入（App 层）

- **图形**：GLES/Vulkan → ANGLE → MoltenVK → Metal（`CAMetalLayer` + `IOSurface`）。`CADisplayLink` 跟随 ProMotion 最高 120Hz。
- **输入**：`MultiTouchBridge` 把 `UITouch` 映射为 Android `MotionEvent`，最多 10 点，坐标按客体分辨率缩放。
- **HAL 透传**：camera→AVFoundation、GNSS→CoreLocation、vibrator→CoreHaptics（后续阶段）。

## 5. 存储

`system.erofs` 只读镜像 + overlay 挂载 `/system`/`/vendor`/`/apex`。EROFS 零解压是秒级启动的关键。

## 6. 与 twoyi / Andarium 的对应关系

| Graft 模块 | twoyi 对应 | Andarium 对应 |
|---|---|---|
| `aot/` | AOT 2852 单元 + musttail 块链接 | AOT（开发中） |
| `xmem` + 解释器 | blocks/step 引擎 + 软件 TLB | 线程化解释器 |
| `abi/binder|futex` | neo 运行时 vbinder/futex PI | UML 内核原生 |
| `MetalDisplay` | display.metal + MoltenVK | KosmicKrisp + Zink |
| 无（用户态 VMA） | 48-bit VMA | 固定 48 GiB 内核窗口（需 EVA） |

## 7. 已知限制（M2.6 完成后）

- **执行链路已通**：AArch64 解释器 (`interp.rs`) + ELF 加载器 (`loader.rs`) 能跑真实静态 ELF 并经 `graft_run_elf()` 返回 stdout，验收固件 `hello.elf` 输出 `hello\n`。
- **块解释器已通**（`blocks.rs`）：guest 代码预解码成基本块 + 256 槽 L1 缓存，纯数据、零可执行内存，免 JIT 设备可用；`graft_run_elf_block()` 回传命中统计。与单步解释器共用 `exec_one` 内核，语义零漂移。
- **方向修正**：iOS 是 ARM64，客体代码与宿主同指令集，不需要逐指令二进制翻译。原"binaryen DBT"方案已废弃；解释器/块解释器是正确性地基，AOT 仅作为性能叠加（构建期把代码编入签名 `__TEXT`）。
- 解释器当前覆盖 M1/M2 指令子集（含 ADD/SUB 寄存器），浮点/SIMD/原子/更多 syscall 待后续补齐。
- **JIT 地基已接入**（`jit.rs`）：ARM64 同构直通 + Henge 式 `movz w0,#42` 自检（aarch64 host 上 RW→RX split 后真实调用，返回 42 才算可用）。三设备授权路径建模完成（越狱 / 调试器 bless / iOS 27 自配对），Swift `JITManager` 以自检为准。但仍只是地基：完整 DBT（访存 inline TLB、块链、PAC 降级、系统寄存器改写）未做，JIT 目前只覆盖纯计算直通块，ctrl-flow/访存/SVC 仍回退解释器。stock iOS 未授权时不会走执行路径。
- 动态段已解析（DT_NEEDED/DT_STRTAB/DT_RELA），但**重定位实际应用**与符号绑定待 M2。
- 客体 rootfs（system.erofs）未随工程提供，需单独构建 AOSP。
- Binder/futex 目前是数据结构与分派框架，具体 syscall 实现待补。
- 未做 DEX 验证与 binary XML 解码。

详见 [ROADMAP.md](ROADMAP.md)。
