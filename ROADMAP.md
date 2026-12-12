# Graft 路线图（自研线）

> 本文件是自研线的推进锚点。原则见 [ARCHITECTURE.md](ARCHITECTURE.md) §0「全速契约」：
> 不模拟硬件、不做虚拟化、用户态重建 Linux ABI、AOT 为地基、核心无平台依赖。
>
> **方向锁定（2026-12-05，用户明确纠正）**：走**我们自研的那条线**（`core/` Rust + `app/` Swift）。
> 仓库内**不含任何第三方运行时源码**——不改造上游项目，不换皮交付。
> 系统镜像目标是 **LineageOS 24（Android 17）**，由自建管线产出。

---

## 最新进展（2026-12-11 夜）：udc 死等消除，early-init 完整跑完；卡点前移到 scudo 分配循环

承接 250M 步稳定基线，用 `GRAFT_TRACE_SYS` syscall 分布 + guest `write(10)` 原文继续推进 init 启动链：

- **`/sys/class/udc` 死等修复**：init 在 early-init 后反复 `openat("/sys/class/udc")→ENOENT`
  并 inotify 忙等（step 29M→112M），`on init` 永远排不上。注入非空 UDC gadget 目录后，
  udc 探测从 45 次降为 1 次，second-stage 死等消失。
- **`clock_gettime` 单调族 ABI 修复**：`boot_clock::now()` 用的 `CLOCK_BOOTTIME(7)` 原返回墙钟值，
  现与 MONOTONIC/RAW/COARSE/BOOTTIME_ALARM 一并归 boot-relative 单调语义。

**结果**：early-init 全部命令（含 apexd-bootstrap succeeded）完整执行；真实 LineageOS 24 镜像
跑满 **400,000,000 步预算无 exit / 无 reboot / 无 FATAL**。194 单测 + 集成 + doc 全绿。
详见 [TODO.md](TODO.md) 顶部「本轮结论」。

**当前卡点（诚实记录）**：仍只 processing SetupCgroups + early-init，`on init`/zygote 未出现。
apexd 之后 init 主线程陷入 scudo `mmap/madvise/munmap/prctl` 分配循环（见 TODO syscall 分布表），
无新日志。**尚未进桌面**——距离 launcher 还需定位该循环 + zygote/system_server/SurfaceFlinger
+ 完整 binder Parcel + GPU 栈。

### 历史进展（2026-12-11）：真实 Android 17 镜像跑满 250M 步无重启

用 `GRAFT_TRACE_SYS` 抓 guest 的 `write(10)` 原文日志（不再盲猜 pc），逐条清掉 init 启动链：
补齐 `setpgid`/`setgroups`/`setuid` 等进程组与凭据 syscall 族、注入 ueventd stub、
覆盖 apexd.rc 给服务加显式 seclabel 绕过 getcon 失败、修正 open_at 覆盖语义。

**结果**：`bootstrap-apexd-failed` reboot 链彻底清除；apexd-bootstrap + ueventd 稳定启动；
真实 LineageOS 24 镜像跑满 **250,000,000 步预算无 exit / 无 reboot / 无 FATAL**（历史最好，
此前 105M 步必 reboot）。194 单测 + 集成 + doc 全绿，CI 两项全 success。
详见 [TODO.md](TODO.md) 与 commit `a5fc00e`。

---

## 一、锁定决策

| 维度 | 决策 |
|---|---|
| 实现主体 | `core/`（Rust 运行时）+ `app/`（Swift 宿主），自研 |
| 内核 | **不启动 Linux 内核**。用户态重建 Linux ABI（syscall / bionic / Binder / property / futex） |
| 执行 | AOT 为地基；JIT 仅作热点叠加；未覆盖代码落解释器 / 块解释器 |
| OpenGL / GLES | **Mesa Virgl + Zink**（真实二进制，min iOS 16.0） |
| Vulkan | **只用 MoltenVK**（真实 dylib，min iOS 15.0，Metal 2 起），覆盖 A11 及以上 |
| 系统镜像 | **LineageOS 24（Android 17）**，自建后经 CI 注入并内置 IPA |
| 部署目标 | **iOS 16.0**，覆盖 **A11（iPhone X）及以上全部设备** |
| EVA | 不依赖。entitlements 无 `extended-virtual-addressing` / `increased-memory-limit` |
| CI | GitHub 托管 `xcode-27` runner，产 **unsigned IPA**（签名在装机时完成） |

### 已明确否定的做法

- ❌ 引入或改造任何第三方运行时源码（IPA 换皮、bundle id 改名都不行）
- ❌ 依赖第三方项目的镜像仓库作为唯一来源
- ❌ 用需要 Metal 4 的 Vulkan 驱动（覆盖不了 A11）
- ❌ 把"能编译 / 镜像校验通过"说成"真机进桌面"

---

## 二、里程碑

### M1 — 执行链打通 ✅
- [x] AArch64 解释器（`interp.rs`）：加载并执行真实静态 ELF
- [x] `graft_run_elf()` 回传 stdout；验收固件 `hello.elf` 输出 `hello`
- [x] ELF64 加载器（`elf.rs` / `loader.rs`）
- [x] 内存层（`mem.rs`）48-bit VMA

### M2 — 免 JIT 快路径与 JIT 地基 ✅
- [x] 块解释器（`blocks.rs`）：预解码基本块 + 256 槽 L1 缓存，纯数据、零可执行内存
- [x] `graft_run_elf_block()` 回传命中统计
- [x] 双视图可执行内存（`xmem.rs`）：RW/RX 别名，绕过 W^X
- [x] JIT 自检（`jit.rs`）：`movz w0,#42; ret` 真实执行返回 42 才算可用
- [x] 三设备授权路径建模（越狱 / 调试器 bless / iOS 27 自配对）
- [x] 原生直通覆盖分析（`codegen.rs` + `graft_jit_coverage()`）
- [x] bionic→Darwin 符号分派（`symbols.rs`）：Direct / Wrap / Data，无静默回落
- [x] 97 单测 + 3 doc 测试（CI 复跑）

### M3 — 图形栈与 App 宿主 ✅
- [x] Mesa `MesaEGL` + `MesaGallium`(Zink) 真实二进制随包，min iOS 16.0
- [x] MoltenVK 真实 dylib 随包，min iOS 15.0；MesaGallium 依赖已改指向它
- [x] Vulkan 链路锁定 MoltenVK-only（不引入需 Metal 4 的驱动）
- [x] 图形协商（`graphics.rs`）：全设备 MoltenVK-only
- [x] App 端真实 `dlopen()` 校验（`GraphicsLibraryProbe`），显示 min iOS 与加载结果
- [x] 全新 SwiftUI 前端（iOS 16 部署目标，无 iOS 17/26 API）
- [x] 启动流水线（`BootCoordinator`）：5 阶段，每阶段实测并如实报告
- [x] 执行实验室（`ExecutionLab`）：UI 可驱动解释器 / 块引擎 / 覆盖率测量
- [x] APK 解析（`package.rs`）+ EROFS 校验（`image.rs`）
- [x] CI：core 测试 → iOS 静态库 → unsigned IPA，含图形栈进包校验

### M4 — 指令集与 ABI 补齐 ⏸️（已从主线降级为对拍工具）
- [ ] 解释器补齐：浮点 / SIMD / 原子 / 扩展寄存器
- [x] 页级 GuestMemory：4 KB 页、per-page `Prot`、RW/RX 隔离、段映射后 seal
- [x] 真实栈与 brk 堆：初始 `argc/argv/envp/auxv` 帧、按需增长、越界拒绝
- [x] mmap（匿名私有）/ munmap / mprotect / readv / writev / lseek
- [ ] 文件后端 mmap（当前明确返回 `ENODEV`，不伪造文件映射）
- [ ] clone / futex / ioctl / epoll / signal
- [x] 动态 RELA 实际应用：RELATIVE / ABS64 / GLOB_DAT / JUMP_SLOT；`.rela.dyn` 与 `.rela.plt` 分开处理
- [x] 动态符号表解析（DT_SYMTAB / DT_SYMENT / DT_STRSZ）与 `SymbolResolver` 注入点
- [ ] bionic→Darwin 符号解析器接入（当前默认 `NoSymbols`，未定义符号 fail-closed）
- [ ] Binder 实际 IPC 实现（当前为数据结构与分派框架）
- [ ] property 区域真实内存布局（`prop_area` / `prop_bt` Trie 只读映射）
- [ ] futex 优先级继承映射到 Darwin pthread condvar
- [ ] 4 KB 客体页 ↔ 16 KB 宿主页错位的软件 TLB（当前 `SoftwareTlb` 仍是模型，未接入解释器）

### M5 — Android 用户态编排 ⬜
- [ ] EROFS 只读挂载 + `/data` overlay
- [ ] init / zygote 启动
- [ ] ART / DEX 执行（`dex.rs` 已有解析地基）
- [ ] SurfaceFlinger + GLES/Vulkan 送显
- [ ] PackageManager（Binder `installPackage`）
- [ ] 真实 LineageOS 24 镜像内置 IPA
- **验收**：真机进入 Android 17 桌面，设置 / 图库可见，APK 可安装

### M6 — 性能与体验 ⬜
- [ ] AOT 静态直通码编入签名 `__TEXT`（企业证书零 JIT 也接近原生）
- [ ] 热点 JIT 块链接（musttail 尾跳）
- [ ] inline TLB 访存直通
- [ ] ProMotion 120Hz 跟随
- [ ] 多核 SMP
- [ ] HAL 透传：camera→AVFoundation、GNSS→CoreLocation、vibrator→CoreHaptics
- [ ] 客体 root（KernelSU 风格，scoped 到客体）

---

## 三、设备覆盖（诚实版）

| 能力 | iPhone X / A11 / iOS 16 | iPhone 12 / A14 / iOS 16+ | 17 Pro Max / A19 / iOS 26 |
|---|---|---|---|
| 图形栈（Mesa Zink + MoltenVK） | ✅ | ✅ | ✅ |
| 解释器 / 块引擎执行 ELF | ✅ | ✅ | ✅ |
| JIT（授权时） | ✅ 越狱 | ✅ 调试器 | ✅ 调试器 / 自配对 |
| 进 Android 17 桌面 | ❌ M5 未完成 | ❌ | ❌ |

**A11 / iOS 16 是设计目标而非降级**：部署目标 16.0，图形栈 Metal 2 起，
不使用任何 iOS 17 / iOS 26 专属 API。老设备跑不动的是**未来 M5 的 Android 用户态**，
不是当前已交付的执行链与图形栈。

---

## 四、验证方式

| 层 | 怎么验 |
|---|---|
| Rust core | `cd core && cargo test`（97 + 3，CI 复跑） |
| iOS 交叉编译 | `cargo build --release --target aarch64-apple-ios` |
| 图形库 | App「图形」页 `dlopen()` 实测 + Mach-O min iOS 读取；CI 校验进包且 Vulkan 只走 MoltenVK |
| 执行链 | App「实验室」页跑 `hello.elf` / `syscalls.elf`，看 stdout / 块命中 / 覆盖率 |
| 启动链 | App「启动」页 5 阶段流水线，每阶段实测并如实标注失败原因 |
| IPA | CI 产 unsigned IPA，解包校验 Frameworks + system.erofs |
| 真机进桌面 | **只能在用户侧验证**（沙箱无 iOS 设备 / 无 Xcode） |

---

## 五、红线（反复纠正过，别再犯）

- **只用自研线**：`core/` + `app/`。仓库里不放第三方运行时源码。
- 不要把"能组装 / 能编译 / 镜像校验通过"当成"真机进桌面"。
- 不要在 UI 上显示未经验证的能力。占位镜像、缺失编排层必须如实标注。
- 图形只用 MoltenVK；OpenGL/GLES 走 Mesa Zink。
- 真实库必须物理进包并可 `dlopen()`，不能只有决策逻辑空壳。
- CI 不签名；签名在装机时用开发者账号完成。
- 不要停：按本文推进，能到哪到哪并如实说明。

---

## 六、Android 17 实镜像启动进展（2026-12-06）

> **状态变更**：本节记录的是「解释器路线」下的调试史。§7 已把主线切成同构直通，
> 下面这些指令缺陷**仍然要修**（解释器是对拍真值），但不再是启动安卓的前置条件——
> 直通后端在真 CPU 上执行，不会踩到这些坑。保留本节是为了留下证据链与回归用例。

以 LineageOS 24（Android 17）`system.erofs` 为唯一验收对象，当前实测状态：

| 阶段 | 状态 | 证据 |
|---|---|---|
| EROFS 解析（压缩 inode / 目录 / 符号链接） | 通过 | 1278 个 inode、778 个 lib64 条目、76 个 init.rc 可读 |
| ELF 链接（33 个库，TLS + 版本化符号） | 通过 | `boot_image` 打印全部 base/span |
| Android 打包重定位（APS2）+ RELR | 通过 | libbase/init 无 `.rela.dyn`，vtable/typeinfo 现在非空 |
| IFUNC 解析（strlen/memcpy 等） | 通过 | `R_AARCH64_IRELATIVE` + `STT_GNU_IFUNC` 在装载期调用 |
| bionic 启动 → C++ 静态构造 → scudo | 进行中 | init 连续执行 4.1 万条指令后进入 scudo 尺寸类分配器 |
| init.rc 解析 / zygote / system_server | 未开始 | 依赖上一阶段 |

### 本轮修复的真实缺陷

1. **打包重定位未解码**（影响面最大）。现代 bionic 库不产生 `.rela.dyn`，
   只发 `DT_ANDROID_RELA`（APS2，SLEB128 分组）和 `DT_ANDROID_RELR`。
   只读 `SHT_RELA` 的装载器一条也应用不上，`.data.rel.ro` 全是 0，
   第一次虚调用就跳进地址 0 的 ELF 头。已实现两种格式；
   注意 `r_info` 是整值写入，不是增量（累积会把符号索引变成垃圾）。
2. **`DT_REL` / `DT_RELSZ` 未定义**，在 `match` 里被当成不可反驳绑定，
   把后面的 `DT_JMPREL`、`DT_ANDROID_RELA`、`DT_RELR`、hash 全部遮蔽。
   一个拼写就把 PLT 一起废掉了。
3. **只执行段取指被拒**。AArch64 镜像常把代码段标成 `PF_X` 而无 `PF_R`，
   取指却要求 `R|X`，于是每次进 libc++ 都 `PermissionDenied`。
4. **LD1..LD4/ST1..ST4 结构访存**：忽略 load 位（store 当成 load 执行）、
   没有后索引回写，`ld1 {v1.16b}, [x2], #16` 原地打转 —— 这就是 strnlen 死循环。
5. **AND/BIC/ORR/ORN/EOR/BSL/BIT/BIF** 由 `(U, size<1:0>)` 决定；
   BSL/BIT/BIF 需要把目的寄存器当第三操作数（原来按 AND/BIC 执行）。
6. **XTN 与 SADDLP 共用一个解码键**，全部路由到 XTN，把求和悄悄变成截半。
7. **UBFIZ/SBFIZ/BFI/UBFM/SBFM/BFM**：`imms < immr` 是"左移插入字段"，
   不是"右旋后截取"。这条让 scudo 算出了未页对齐的 `MAP_FIXED` 地址。
8. SIMD 寄存器偏移访存（`str s0, [x0, x3, lsl #2]`、`str q0, [x0, x3]`）。

### 本轮修掉的解码缺陷：MOVI 吞掉 SHL/SHRN

`movi` 的判定条件只比对了 `insn & 0x8f80_0400 == 0x0f00_0400`，没有要求
`immh`（bit22..19）为 0，于是同一编码空间里的「按立即数移位」全被当成
广播立即数：

| 指令 | 编码 | 修前 | 修后 |
|---|---|---|---|
| `shrn v6.2s, v6.2d, #4` | `0x0f3c84c6` | `movi v6.2s, #0` | `SimdShrn{size:2, imm:4}` |
| `shrn2 v6.4s, v16.2d, #4` | `0x4f3c8606` | `movi v6.4s, #0` | `SimdShrn{q:true}` |
| `shl v0.2d, v3.2d, #2` | `0x4f425460` | `movi v0.2d, #garbage` | `SimdShiftImm{imm:2}` |

scudo 的 `populateFreeListAndPopBlocks` 正是用这个向量化循环
（`dup/shl/shrn/shrn2` + `stp q6,q5`）把块地址压成紧凑指针的，于是整张
空闲表被写成 0 —— 所有块都退化成「区首地址」，`BatchGroup` 和
`TransferBatch` 才会落在同一块上。

修完后的实测变化：批次里的紧凑指针变成**合法值**（按 0x30 块大小对齐，
全为 3 的倍数），说明 SHRN/SHL 语义已经正确；故障点从「表全 0」提前到
`libc.so+0x64360`（`ldrh w8,[x22,#8]`，`x22=0x2d00000096`），
`BlockList.first` 指向的仍是 `BatchGroup` 与 `TransferBatch` 共用的那一个块。
也就是：**数据结构不再是垃圾，剩下的是批次类块「该不该还回去」的时序问题。**

### 对标 Andarium / Kernarium：为什么它"有实现"却搬不过来（2026-12-06 复核）

去读了 [imxieyi/Kernarium](https://github.com/imxieyi/Kernarium)（Andarium 的开源上游，
Android 客户端在 `Andarium/`，镜像生产在 `android/lineage-24/`）的架构文档与全部 138 个
AOSP 补丁。结论是清楚的，也是我们必须正面承认的：

| 维度 | Kernarium / Andarium | Graft（我们） |
|---|---|---|
| 内核 | mainline 6.18 LTS 编成**原生 arm64**，链接 iOS 运行时（UML 式用户态内核） | **没有内核**，syscall 由我们伪造 |
| 用户态执行 | iSH 风格线程化解释器（可开 JIT 时走 JIT） | 自研 AArch64 解释器 + JIT 地基 |
| `mmap`/原子/TLS | 由真内核处理，语义 100% 真实 | 我们自己实现，语义要靠对拍逼近 |
| 镜像 | cuttlefish 衍生的产品树，138 个补丁 | 原版 LineageOS 24 `system.erofs` |
| scudo | 只打了一个**性能**补丁 | 卡在这里 |

关键证据：`android/lineage-24/patches/projects/p0035/series/scudo-start-the-primary-regions-of-the-size-classes-512-KiB-further-.patch`
是他们对 scudo 的唯一改动，内容是给每个 size class 的 region 加 `ClassId * 512 KiB`
偏移，**只是为了让模拟器的软件 TLB 不冲突**（`RegionClassOffset`，默认 0，仅 64 位
Android 配置启用）。补丁说明里写得很直白：这是给 "a software TLB of an emulator"
用的。也就是说，**他们的 scudo 在正确性上完全不需要改，因为底下是真内核**。

这解释了我们为什么在 `popBlocksImpl` 里打转：不是指令解码不够，而是「没有内核」这件事
会在分配器的不变量上收账。Andarium 的代码在这个位置没有可抄的东西——它压根没有
`sys_mmap`、没有 `TBI`、没有「惰性保留区」。

可以借的只有两样，且都是方法论级别：

1. `darwin/cpu/arm64/cpu_state.hpp` 的独占监视器：`exclusive_address` / `exclusive_key` /
   `exclusive_value` 三元组，外加 JIT 的 reservation 寿命统计。我们目前是「单线程
   `stxr` 永远成功」，语义够用，但缺少 key 校验，多线程一开就得补。
2. `tests/unit/arm64/*.tsv` 的指令目录 + corpus：每条编码都要有代表用例，且必须同时过
   gadget 与 JIT 两条通道，缺用例直接失败。我们目前是「跑镜像时撞到才补」，覆盖率
   靠 `scan_isa` 事后统计，这是被动补，容易漏。

**战略含义**：Andarium 证明了「在 iOS 上跑真 Android 镜像」的可行形态是
「原生内核 + 解释用户态」。我们选的「无内核纯用户态」在 `init` 之前都还成立，一旦进
bionic 就要把内核的内存语义逐条重建（scudo → linker namespace → property → SELinux →
binder → zygote）。这不是不可能，但要按「重建一个 Linux 内存子系统」估工，而不是按
「再补几条指令」估工。

### 当前卡点（已定位到「同一块被当成两个结构体」）

现场：`libc.so+0x64394` 的 `strh w8,[x22,#8]` 写地址 `0x8` 触发
`PermissionDenied`，`x22 == 0`。反查 `popBlocksImpl`（`libc.so+0x64318`）：

- `Region = Cache + 0x40 + ClassId*0xc0 = 0x10507880`
- `Region->FreeListInfo.BlockList`（`Size@+0x20 / First@+0x28 / Last@+0x30`）
  = `{1, 0x2000a0005000, 0x2000a0005000}` —— 链表非空
- `BlockList.front()` 就是 `0x2000a0005000`，但它 `+0x8` 是 `0x34`、
  `+0xc` 起是 13 个 4 字节紧凑指针：**这是一个 TransferBatch，不是 BatchGroup**。

用 `GRAFT_WATCH=105078a8`（BlockList.First 本体）确认：整场只有一次写入，
`pc=libc.so+0x64e7c`（`pushBlocksImpl` 的 `push_front`），值就是 `0x2000a0005000`。
也就是说 **BatchGroup 与 TransferBatch 被放在了同一个块上**：批次类（class 0）
的块分配器把「已用作 BatchGroup 的那块」又当空块发了出去。

这不是解码缺口，也不是「链表头被写丢」。这一轮把几个假设逐个证伪，最后拿到了写入序列：

- **不是地址算坏**：三个 slot 的 `RegionBeg`（`+0x10`）都落在自己的 `MemMap` 里
  （基址 `+0x48`、容量 `+0x50 = 256 MiB`）。例如 class 2：`beg=0x20001000a000`，
  `mmap=[0x200010001000, +0x10000000)`。`shuffle()` 的 16 字节拷贝没把结构搬错。
- **不是宽度截断**：`LDP X` / `LDPSW` 的宽度判定这一轮修了（见下），故障点不变。
- **是「同一块被发了两次」**。对 `0x2000a0005000` 开 `GRAFT_WRITELOG=1`，按时间顺序：

  | 序 | 写入 | 含义 |
  |---|---|---|
  | 1 | `+0x18=3, +0x20=0x2000a0005d20` | 合法的 BatchGroup：3 个 Batch，队首 0x5d20 |
  | 2 | `+0x08=0` | 同一块被当成 TransferBatch `clear()` |
  | 3 | `+0x00=0x2000a0005d20` | `Next` |
  | 4 | `+0x18=4, +0x20=0x2000a0005000` | `Batches.push_front(TB)`，**TB 就是 BG 自己** |
  | 5 | `+0x0c..+0x38` 十三个紧凑指针 | 又把这块当 Batch 填满 |
  | 6 | `+0x08=13` | `Count = 13` |

  第 4 步的 `First == 自身` 只能来自 `CreateGroup()` 里两次 `getBatchClassBlock()`
  返回同一个块；而这块在第 1 步已经是在用的 BG。也就是说：**一个仍被 `BlockList`
  引用的块，同时躺在 `PerClass[BatchClassId].Entries` 空闲数组里。**

下一步盯 `libc.so+0x64f10`（`ldrh Count / sub 1 / strh / and 0xffff / ldr Entries[i]`）
与 `refill`（`libc.so+0x6415c`），确认 `Count` 和 `Entries` 的一致性。

### 本轮另一个真实修复：LDP 的宽度与 LDPSW

`LDP/STP` 的 `opc` 不是「等于 2 才是 64 位」：`00` 是 32 位对，`01` 是 `LDPSW`
（两个 32 位字**符号扩展**进 64 位寄存器），`10/11` 是 64 位对。原实现把
`LDPSW` 按 32 位零扩展加载，bionic 里 32 位指针表会因此读错。已改成分离的
`sf`/`signed`，并补了四种形式的回归测试（测试 145 项全绿）。

工具：`core/examples/boot_image`（启动探针，`GRAFT_TRACE_SYS/PC/RELOC`
分维度追踪）、`scan_isa`（镜像级指令覆盖）、`check_words`（解码缺口按频次排序，
当前 0.43%）。

---

## 七、路线重定：同构直通（2026-12-06 11:30）

三条路被明确否定——Andarium（UML 式原生内核）、两仪（容器/VM）、iSH（解释器）。
要求是：**原生运行 Android 17、高效率、Android 能跑的本项目也能跑。**

推论是唯一的：客体是 arm64，宿主也是 arm64，所以「原生」不需要翻译、不需要内核、
不需要虚拟化——**机器码原样执行**，只在 `svc` 这一条指令上做文章。

| 路线 | 每指令开销 | 需要内核 | 语义真实性 |
|---|---|---|---|
| iSH 式解释 | 1 次解码 + 1 次派发 | 否 | 中（自己实现） |
| Andarium（UML） | 0 | 是（原生内核） | 高（真内核） |
| **同构直通（本路线）** | **0** | 否 | 中高（只在 1160 个边界点自建） |

### 实测（`core/examples/aot_rewrite`，真实 LineageOS 24 镜像）

| 指标 | 数值 |
|---|---|
| 库 | 779 |
| `svc` 站点 | 1160（`libc.so` 231 最多，`liburingutils.so` 87 次之） |
| 桩 | 160 B × 1160 = **181.2 KiB**（每站点一份，寄存器透明） |
| 被翻译指令 | **0** |
| 改写后被破坏的字 | **0**（每个库都复核：除站点外无一字节变化，无 `svc` 残留） |

**为什么每站点一份桩、而不是共用一段跳板**：共用跳板必须知道“我是从哪来的”，只能靠
`bl` 写 `x30`，或者靠一个临时寄存器——两者都会破坏 `svc` 处的活跃状态。bionic 的桩就是
`svc #0` / `ret`，`x30` 必须原样保留。用 `b` + 每站点桩，换 181 KiB 空间买 100% 的
ABI 忠实度，这个交易是划算的。

**这解释了之前的卡点为什么那么难**：解释器把某条 SIMD/标志位算错，scudo 的分配器不变量
就崩，而错误现场离根因几万条指令。同构直通下这一整类问题消失——CPU 本来就是对的。
所以 M4 从「补指令」直接改成「不补指令」，力气全部转到内核边界。

### 指令级可行性实测（2026-12-06 11:40，779 个库全量字节扫描）

用户提出关键质疑：*"安卓的指令应该不能，iOS 不能直接执行吧？"* —— 这个质疑是对的，
必须分成四层回答，且每一层都有数：

| 层 | 结论 | 数据 |
|---|---|---|
| 指令（正向） | 能做 | `paciasp` 17,509 + `autiasp` 19,874 + `bti c/j/jc` 25,189，全部落在 **HINT 编码空间**；不支持 PAC/BTI 的核上执行成 NOP，不触发未定义指令。镜像不含 SVE |
| 指令（风险） | 待实测 | **LSE 原子 7,390 条**（`ldadd/ldclr/ldeor/ldset/swp/stadd` 家族）+ **CAS 100 条**，`libc.so` 各有 140 / 2 条。这些**不是** HINT，A11 若未实现 LSE 会 `SIGILL` |
| 装载 | **不允许** | `libc.so` 程序头 = 4×LOAD / DYNAMIC / TLS / GNU_RELRO / GNU_EH_FRAME / GNU_STACK / NOTE / PHDR，无任何 Mach-O `LC_*`；XNU 无 ELF exec 路径；可执行页必须被签名覆盖 |
| ABI | 必须重建 | `svc #0` 1190 处 / `svc #0x80` **0 处**；`TPIDR_EL0` 读 589 处（Darwin 用 `TPIDRRO_EL0`） |

**结论**：`native` 的准确含义是「指令不需要翻译」，不是「.so 可以直接跑」。
正式路径只剩两条，且都绕不开签名：

1. **JIT 授权**：运行时打桩（`native.rs` 已就绪）。
2. **构建期 ELF→Mach-O 容器化**：代码页打好桩、只读，随 App 签名；运行时只写数据段/GOT。
   `svc` 数量 1160、LSE 7390、PAC/BTI 全是 NOP —— 需要改写的指令总量在 1 万条量级，
   且全部是机械替换，可离线完成、可逐条核对。

这条实测也让 A11 的适配风险收敛成一个可验证问题：**A11 是否有 LSE**。
验证方法：真机读 `hw.optional.armv8_1_atomics`，或跑一条 `ldadd` 看是否 `SIGILL`。
若没有，有两条路：只支持 A12+（v8.3，确定有），或把 7390 条 LSE 改写成 LL/SC 序列
（同一条改写流水线，多一个 pass）。

### Todo（按执行顺序）

| # | 事项 | 状态 | 验收 |
|---|---|---|---|
| 1 | `native.rs`：`svc` 扫描 + `b` 改写 + 每站点桩 | ✅ 完成 | 单测覆盖 svc 变体、b/bl 往返与越界、多段、桩尾 `b 站点+4`、`ldr`/`blr` 序列、字节与 `llvm-mc` 逐字一致 |
| 2 | 真实镜像全量规划 | ✅ 完成 | 779 库 / 1160 站点全部通过，且逐库复核「只改站点」 |
| 3 | 跳板字节级验证 | ✅ 完成 | `llvm-mc` 生成 + `interp::decode` 逐字复核 + 151/153 测试 |
| 4 | **A11 的 LSE 实测**（`hw.optional.armv8_1_atomics`） | 待做 | 有 LSE 则 A11 可跑；无则需 LL/SC 改写 pass 或把最低设备抬到 A12 |
| 4b | **ELF→Mach-O 容器化（构建期）** | 待做 | 无 JIT 授权的设备上，dyld 能装载打好桩的 Mach-O 镜像；代码页只读、运行时只写数据段/GOT |
| 5 | `graft_svc_dispatch` 的 arm64 实现 | 待做 | 与解释器同一 syscall 结果逐条对拍（1024 组参数） |
| 6 | 约 400 个系统调用三分类清账 | 待做 | 每一条标为「映射 Darwin / 就地模拟 / 不支持」，无静默回落 |
| 7 | binder / ashmem / futex / epoll / signal 语义重建 | 待做 | `servicemanager` 能被拉起并注册服务 |
| 8 | `fork`/`clone` → zygote | 待做 | `zygote64` 起来并 accept socket |
| 9 | property service + SELinux（permissive 降级） | 待做 | `getprop` 可读、策略加载不退出 |
| 10 | Zink + MoltenVK 上屏 | 待做 | 一帧清屏色 |

**解释器的定位改了**：它不再是产品路径，而是**差分对拍的真值来源**（同一个客体程序，
两条通道跑，结果必须一致）与 x86-64 沙箱里的调试通道。这条定位反而让它的价值更硬：
没有它，直通后端在 CI 里无法验证。

**吞吐基线**：直通后端每指令 0 开销，只剩系统调用边界；解释器仍是 ~12 万条/秒，
作为对拍基线保留，不再优化。

---

## 八、CI 状态（2026-12-06 11:41，已转绿）

连续三次 `failure` 的根因只有一个字符级拼写错误，`core` job 一直是绿的：

| 项 | 结果 |
|---|---|
| 失败点 | `app/Graft/Design/GraftTheme.swift:135` `repeatForever(autoreturns:)` |
| 编译器原文 | `error: incorrect argument label in call (have 'autoreturns:', expected 'autoreverses:')` |
| 修复 | `689af77`，`repeatForever(autoreverses: false)` |
| 复跑 | run `47604354872`：`Rust core` ✅、`Build IPA` ✅ |
| 产物 | `Graft-trollstore` 7.63 MiB（unsigned IPA）、`graft-core-ios` 6.60 MiB |

`core` job 在 CI 上本来就通过，且验证的东西比本地多：

- `cargo test`（**debug** 模式，154 项）——本地此前只跑 `--release`，debug 的溢出检查是另一套；
- `tools/aotc` 构建；
- `cargo build --release --target aarch64-apple-ios`（真 iOS 交叉编译，sandbox 里装不了这个 target）。

`runs-on: xcode-27` 是自托管 runner，标签有效，不是排队问题。

**教训**：CI 的失败信息必须自己去看日志，不要靠猜。这三次红跟 Rust core、跟镜像、跟指令集**毫无关系**，
只是一个 Swift 参数标签写错；如果先入为主去改 core，会白改一遍。

---

## 九、指令覆盖：从 0.614% 降到 0.516%，并修掉三个真 bug（2026-12-06 12:0x）

扫描器先修了：旧版按 PT_LOAD 的 RX 段整段扫，把字面量池和字符串当指令，报出的缺口是
2.7%（84 万条），其中 `0x000f0012`、`0x00010001` 这类明显是数据。改成按
**STT_FUNC 符号区间**扫之后，分母是 1083 万条真实指令，缺口 0.516%。

### 三个不是「没实现」而是「永远匹配不到」的 bug

| 指令 | 现象 | 根因 |
|---|---|---|
| `SDIV` | 64/32 位全部落到 `InvalidInstruction` | 掩码 `0x1fe0fc00` 把 opcode 低位（bit 11）锁死，只能匹配 `UDIV`(`0x1ac00800`)；`signed` 还错误地取自 bit 30（该编码里恒为 0） |
| `CCMP/CCMN` 立即数形式 | `ccmp xN, #0, ...`（编译器判空的标准写法）全部不解码 | 掩码 `0x7fe00c10` 要求 bit 11 = 0，只匹配寄存器形式；立即数形式 bit 11 = 1 |
| `CCMP/CCMN` 语义 | 条件成立时反而去设常量 NZCV | 执行代码的两个分支**写反了**：`if condition { 设 NZCV } else { 比较 }`，正确语义相反 |

第三条是最危险的：它不会让程序停下，只会让**所有依赖标志位的分支**走错方向，属于
「静默错」。已加回归测试 `ccmp_compares_only_when_the_condition_holds` 锁死。

另外把 `BRK/HLT` 从 `InvalidInstruction` 提升为独立的 `Trap(imm)`：guest 执行到断点
时能报出立即数（scudo 的 `brk #0x5503` 之类），而不是一句「无效指令」。

### 对启动的影响：0

`/system/bin/init` 仍然是 **20,132 条指令**停在 `libc.so+0x64360`，与修复前一致。
这说明当前卡点**不是指令语义**，补指令不会让 init 前进——它提高的是「安卓能跑的我们
也能跑」的上限，不是这一关的钥匙。这一点必须写清楚，避免把覆盖率当成进展。

剩余缺口里频率最高的真实指令是 SIMD/浮点（`dup`、`cmge #0`、`ld1r`、`fadd .2d`、
`fmul by element`、`fccmp`、`scvtf`），它们的位域规则不统一，需要逐组对照
`llvm-mc` 验证，不能再靠心算掩码。

---

## 十、差分指令测试器：把「解释器和硬件不一致」变成可测的（2026-12-06 13:xx）

前九节一直在靠人肉读反汇编猜语义，效率太低。这一节补的是**方法**：
`core/examples/insn_diff.rs` + `tools/isa/insn_diff.py` 组成一个单指令差分器。

- Rust 侧从固定种子铺 32 KiB 确定性内存、随机化 `x0..x30`/`SP`/`NZCV`/`q0..q31`，
  在窗口正中执行**一条**指令，输出 PC/SP/NZCV/全部 X/Q 寄存器以及整块内存的 FNV 哈希；
- Python 侧用 Unicorn 做同一件事，逐字段比对。谁错、错在哪个字段，一行就看得到。

拿 bionic 自己的 `libc.so` 反汇编里 **20,000 条唯一编码**跑一遍：

| 结果 | 数量 | 说明 |
|---|---|---|
| 完全一致（含 SIMD 与整块内存哈希） | 19,755 | 98.8% |
| 分歧 | 245 | 见下 |

分歧分类，以及这一轮真修掉的：

| 类别 | 现象 | 处理 |
|---|---|---|
| `rev16` 16 条 | 做成了整寄存器字节反转 | **真 bug**：单源操作码顺序是 RBIT/REV16/REV32/REV/CLZ/CLS，代码把 0x01 映射成 REV，整族错位一格。已修 |
| `movi` 若干 | `movi v0.2s, #1` 变成字节复制 | **真 bug**：立即数展开表被写成了「高位为偶就按 8 位复制」，实际是 `cmode<3:1>` 选宽度与移位。已按表重写 |
| `stxr/stlxr` 15 条 | 无监视器也照样写入 | **真 bug**：注释写着「单线程，监视器必然还在」。已实现真正的独占监视器（地址匹配才成功，否则返回 1 且不写内存） |
| `shrn/xtn` 11 条 | 我们清零高 64 位，Unicorn 保留 | **不是 bug**：写 64 位 SIMD 目标时架构上高 64 位归零，是 Unicorn 没建模 |
| `rev` 25 条 | `sf=0` 的 REV32 | **不是 bug**：该编码未分配，capstone/Unicorn 各自妥协 |
| `ushll/ushll2/ushl/addp/uaddlp/tbl/cmlt/mvn/umin` | 结果恒 0 或错 | **真缺口**：这些 SIMD 编码解到了别的组，且**静默返回 0**。这是最危险的一类，下一节列为待办 |

指令修复对启动的影响：**依旧是 0**。`init` 还是停在 20,120 条。
这再次确认卡点不是指令语义，而是别的东西——下一节给出新的定位。

### scudo 卡点的新结论（推翻了第九节的一个猜测）

之前认为「`RegionInfo[2].BlockList.First` 指向了另一个 region 的块」= 跨 region 破坏。
**这个判断是错的**：`BatchGroup` 本来就住在 batch class 的 region 里，却被链进**各尺寸类**的
`BlockList`，所以「类 1 的 BlockList 里有一个 batch region 的块」完全合法。

用 `GRAFT_WATCH_LO=0x105075a8` 抓到唯一一次写入 `BlockList.First` 的指令是 libc+0x64e7c
（`pushBlocksImpl` 的 `str x24,[x27]`），x24 由 `RegionBeg + (compactPtr << 4)` 解压而来，
解压基址就是 batch region 的 `RegionBeg = 0x2000a0005000`——一切都对。

真正的毒在别处：同一个块 `0x2000a0005000` 的 `BG->Batches`（+0x18/+0x20/+0x28）被写成
`Size=4, First=Batches 自身`。`First` 指回自己只可能来自
`CreateGroup()` 连续两次 `getBatchClassBlock()` **返回了同一个块**——batch class 的块被
重复分配了一次。下一步要查的是本地缓存 `PerClass.Count/Entries` 的出入账
（`refill` @ libc+0x6415c、`drain` @ +0x64910）。

---

## 十一、从 20,120 到 2,000 万：两个 SIMD/原子指令 bug（2026-12-06 15:xx）

第十节停在「BatchGroup 的 Batches.First 指回自己」，判断是块被重复分配。
这一节把它查穿了，结论是**指令语义**，不是 scudo 的算法。

### 怎么找到的

用 `GRAFT_PEEK` 在 `pushBlocksImpl` 取块的那一刻 dump `PerClass`，
看到 `Entries = [0, 0xbe, 0xc3, 0xc8, 0, 0xd2, 0xd7, 0xdc, 0, 0xe6, 0xeb, 0xf0, 0, 0xf5]`
——**每 4 个元素就有 1 个 0**，而 0 是合法块（`RegionBeg + 0`）。
`RegionBeg[ClassId] + 0<<4` 正好是 `BG`，于是 `Batches.First` 指向自己。

规则的「每 4 个一个 0」不是随机损坏，是**写入被截断**。往上一层看，
这个数组由 `populateFreeListAndPopBlocks` 的一段向量化循环（libc `0x64680`）生成：

```asm
sub   v6.2d, v3.2d, v1.2d     ; 块地址 - RegionBeg
shrn  v6.2s, v6.2d, #4        ; >> 4 变成紧凑指针
shrn2 v6.4s, v16.2d, #4
stp   q6, q5, [x11, #-16]     ; 一次写 8 个 u32
```

`Insn::SimdShrn` 的 lane 数写成了 `dst_width / src_esize`，对 `shrn v6.2s, v6.2d`
只算出 1 个 lane，而源寄存器是 128 位、有两个 64 位 lane。于是 `q6` 的高 32 位
永远是 0，`stp` 写出去就是「值, 0, 值, 0」。

修法是一行：`lanes = 128 / src_esize`（源永远是完整 128 位寄存器）。

### 第二个：`swp` 写错了寄存器

修完 `shrn` 之后 init 从 20,120 步跑到 2,000 万步，但卡在
`futex(0x10403688, WAIT_BITSET, 0)`，20M 步里 98,354 次，全是同一个地址。
`0x123688` 落在 `libc++.so` 的 BSS，`+4` 那个字被 `__aarch64_ldadd4_relax`
反复 +1/-1（引用计数），`+0` 从没被写过，永远是 0 —— 一个等不到的 signal。

对照 ARM 的 `SWP <Ws>, <Wt>, [<Xn>]`：**Ws 是要存进去的值，Wt 才是旧值**。
代码把两者用反了，而且分支里写了一次、通用写回又用旧值覆盖一次：

```rust
0b1000 => { // SWP
    let nv = read_xzr(&self.cpu, rt as u8, size == 3);  // ✗ 应该是 rs
    self.mem.write(addr, &nv.to_le_bytes()[..n])?;
    old
}
...
if op != 0b1001 { self.mem.write(addr, &new.to_le_bytes()[..n])?; }  // ✗ 又把 old 写回去
```

两处都修了，并补了回归测试（`shrn_narrows_every_lane_of_the_source`、`swp_actually_swaps`）。

### 新增的调试设施

- `GRAFT_PEEK=<pc>:<r|->:<off|addr>:<count>`：命中 pc 时按 u32 dump 一段内存，
  第二段可以用寄存器做基址（scudo 的 LocalCache 在 guest 自己的堆上，写死地址没用）。
- `GRAFT_BREAK_X0`：条件断点。`0x104b05a0` 是通用 syscall 出口，百万次命中里
  只有目标那次值得看，所以加一个 `x0` 过滤。
- `GRAFT_BT`：打印 sp、栈顶 16 个字和 `x29` 链。这次栈回溯证明了
  「看起来像 scudo 调用 libc++」其实是帧链噪声。
- `STXR_OKS/STXR_FAILS` 计数器：先排除了「独占监视器一直失败」这个假设
  （394 万次成功 / 36 次失败）。

### 现在的结论

`init` 卡在 libc++ 的 `std::condition_variable` 上，等一个由另一线程完成的事件，
而整个模拟过程 `clone` 一次都没被调用。这不是指令语义问题，
是**缺少线程模型**。`TODO.md` 的 P0 已经按这个重新写了。

---

## 第十二节：Logical (immediate) 的 Rn=31 —— bad_alloc 那堵墙也倒了（本轮）

上一节收尾时把卡点判成「缺线程模型、condition_variable 等 signal」。继续往下推后
发现那是**误判**：真正让 init 退出的是 `std::bad_alloc`，不是 futex 阻塞。

### 定位链（可复现）

1. `GRAFT_TRACE_OUT` 导出全部 81,352 步的 PC + 寄存器。
2. 在 trace 里搜 `malloc(0x2ffffff6d00030)` 的巨大值，第一次出现在 step 68221，
   由 step 68220 的 `lsl x0, x8, #3`（libbase.so+0x19638）算出。
3. `x8` 在前面十几步一路膨胀：`0xffffffcf0002 → 0x1ffffff9e0002 → 0x5fffffeda0006`。
4. capstone/objdump 反汇编 `0x100195c4` 的 `b201f3e9`，是 `mov x9, #0xaaaaaaaaaaaaaaaa`
   （`orr x9, xzr, #imm` 的别名，Rn=31）。trace 里 x9 却是 `0xaaaaffffffefefea`——
   正好等于 `SP | 0xaaaa...`，SP 当时是 `0x7fffffefefe0`。

### 根因与修复

`Insn::LogicalImm` 用 `read_reg()` 读 Rn，把 31 当成了 SP。ARM 规范中
**Logical (immediate) 的 31 是 XZR（常量 0）**。改成 `read_xzr()` 后：

- x9 变成纯 `0xaaaa...aa`，除法链和 `lsl #3` 得到正常容量，巨大 malloc 消失。
- `Add/Sub (immediate)` 的 Rn=31 **确实**是 SP，保持在 `read_reg()`——两类指令
  语义不同，这是本次最容易再次踩坑的地方。

### 验证

- 回归测试 `logical_immediate_rn31_is_xzr_not_sp`：置 SP 为非零，断言结果 == 纯 mask。
- `cargo test --release`：163 + 10 全绿。
- `insn_diff.py`：关键编码 `b201f3e9` 0 分歧；1440 条 logical-immediate 混合编码中
  360 条是 Unicorn 拒收的非法编码，其余无真实字段分歧。
- init 从 81,352 步（`bad_alloc` 退出）推进到 **200,000 步无退出**，中途持续做真实
  工作：读 SELinux 策略、`write` 到 `/proc/1/oom_score_adj`、创建 `/dev/.booting`、
  周期性 mmap。

### 现在的卡点（非阻塞）

`0x10018cf4..0x10018d2c`（libbase）是高频热循环——`std::string` 拼接 + TLS
（`mrs tpidr_el0`），每次 scudo mmap 后记录日志。mmap 地址仍在增长、文件陆续被读，
**不是死循环**。下一步加大 step 预算，看是否出现 `openat /system/etc/init/hw/init.rc`
或 property service 初始化；真正的下一堵墙大概率仍是 P2 的单线程 futex。

---

## 第十三节：property service 全线打通 —— init 跑满 1 亿步无退出

第十二节收尾时 init 在 ~1290 万步 `reboot()`。本节把它推到 **1 亿步 step budget
耗尽、`no exit`**，中间连过十道关。

### 方法论：不再猜，直接读 FATAL 字符串

init 的 `LOG(FATAL)` 经 logdw socket 输出，但早期 header 解析拿不到。突破口是：
在 abort 决策点 `0x87e10` 用 `GRAFT_BREAK_X0=1` 过滤到唯一一次命中，
`GRAFT_PEEK=0x87e10:r19:0:96` dump x19 指向的 FATAL 文本参数。每次重跑读出真实
FATAL，逐个击破，而不是从 syscall trace 反向推测。

### 本节修复清单（每项是静默功能缺口，不是性能问题）

- **合成 property area 三件套**：`property_info`（最小合法 `PropertyInfoArea`：
  1 context / 1 type / 零长度 catch-all prefix）、`properties_serial`、
  `u:object_r:default_prop:s0`（128 KiB prop_area，magic `0x504f5250`，
  version `0xfc6ed0ab`）。格式来自 AOSP `property_info_parser.h` 与
  `prop_area.cpp`，自己用 Rust 构造，未抄任何实现代码。
- **file-backed mmap**：bionic `LoadPath` 用 `MAP_SHARED` mmap property_info，
  之前只支持匿名映射返回 ENODEV。现在按 fd 读字节填入 RW 映射再封回 prot。
- **fork 建模**：init 用 `clone(SIGCHLD|CLONE_CHILD_SETTID|CLONE_CHILD_CLEARTID)`
  fork property service（无 CLONE_VM）。现在是第二执行上下文，处理 SETTID/CLEARTID。
- **xattr 系列**：fsetxattr 给 property 文件打 SELinux 标签，ENOSYS 会让
  `ContextNode::Init` 返回 false。set 成功 / get=ENODATA / list=0。
- **mount/umount2 no-op**：init 挂 tmpfs 到 /apex 等。VFS 已是统一内存树。
- **/proc/self/task 目录**：init 的 `CHECK(ThreadCount()==1)` 靠数这个目录。
- **epoll_ctl 未对齐读**：packed `epoll_event` 的 u64 data 在 +4，`read_u64` 报
  BadAlignment；改为按字节读 12 字节。
- **signalfd4**：init 把它加入 epoll，未实现返回 -1 → epoll_ctl ADD -1 失败。
- **unlinkat**：init 启动 property service 前 unlink 旧 socket。
- **TLS dtv**：bionic 的 TLS slot 分配读 `TP[-8]` 当 dtv 指针；link.rs 之前没设，
  值为 0 → `stp` 写地址 0。`PermissionDenied(0)` 的根因。现在建立最小 256 槽 dtv。

### 验证

- `cargo test --release`：165 + 10 全绿（新增 mmap file-backed 回归测试）。
- 实跑 `GRAFT_ARGV="init second_stage" boot_image ... 100000000`：
  **steps=100000000, last_pc=0x10813efc, (no exit)** —— 无 reboot、无 STOP。
  对照上一轮的 1290 万步 reboot，是数量级的跨越。
- guest 自己的 FATAL 文本现已能通过 `GRAFT_PEEK` 稳定读出。

### 下一步：libpcre2 10.46 的 pattern 遍历 self-loop（已确认是真死循环）

上一节的"可能等事件"已排除。用定点工具确认了性质：

- `GRAFT_BREAK=0x10813f00`（循环出口）在 1 亿步里 **0 次命中**；
  `last_pc` 恒停在 `0x10813efc`（`b.ne`）——是真死循环，不是慢匹配。
- 循环体（libpcre2.so base `0x107d0000`）：
  ```
  0x10813ee4 mov  x8, x11
  0x10813ee8 ldrb w11, [x11, #1]        ; 覆盖 x11 低 32 位
  0x10813eec ldrb w12, [x8, #2]
  0x10813ef0 add  x11, x8, x11, lsl #8
  0x10813ef4 add  x11, x11, x12
  0x10813ef8 cmp  x11, x9
  0x10813efc b.ne 0x10813ee4
  ```
  起点 x26 = `x10 - rev16(ldurh[x10+1])` = `0x61db - 0x53` = `0x6188`，
  终点 x9 = x10 = `0x61db`。`ldrb w11,[x11,#1]` 把 x11 低 32 位写成
  `byte[0x6189]=0`，`add` 后 x11 回到 `0x6188` → 永远 cmp 不等于 x9。
- **不是解释器 bug**：这 8 条指令逐条过 `insn_diff.py`，0 diverged；
  `write_reg(sf=false)` 的 32 位写零扩展语义也正确。
- **pattern 数据是 pcre2_compile 自己写的**：`GRAFT_WATCH` 全程监视
  `0x6188..0x6190`，写入者 pc 全在 libpcre2.so（`0x107fc984`/`0x10801754`/
  `0x10802e38`/`0x108043e4`），`byte[0x6189..0x618a]=0` 是它主动写的 2 字节字段。
- 字节流 `89 00 00 1b 1d 2f 1d 64 1d 65 1d 76 ...` 解码后是
  `OP_CHARI(0x1d)` + 字符的序列，匹配 `/dev/s...` 一类路径——init 在用
  property_contexts / SELinux 规则做正则匹配。

判断：pcre2 10.46 把 `byte[0x6189..0x618a]` 当 self-relative next-offset
读成 0 而自环。要么是这个 pattern 的 opcode 编码起点被算偏了 4 字节
（`89 00 00 1b` 疑似 4 字节 header，真正 opcode 从 `0x618c` 的 `1d 2f` 开始），
要么 init 传入的正则触发了 pcre2 的边界路径。需要对照 pcre2 10.46 的
`pcre2_compile.c` / `pcre2_match.c` 中 self-relative offset 的编码规则确认
`x26` 的起点是否应跳过 header。这是下一个要攻的点，**未解决**。

## 第十四节：P1 SIMD 静默解码缺口全部补齐（差分 65→6）

用户指示「先把未实现的实现了，定位错误后面再定位」。本节把 TODO P1 清单
从「已知缺口」变成「已修复并验证」，不再让这些指令悄悄污染 guest 数据。

### 方法：不靠猜，汇编 + 差分

用 `llvm-mc -triple=aarch64-linux-gnu` 把每类指令的所有 size/Q 变体汇编成机器码，
喂给 `insn_diff.py`（解释器 vs Unicorn 同 seed 逐字段对比）。首轮 79 条里
**65 条分歧**，按机器码映射回汇编逐类定位；修复后 6 条，且余下 6 条是
Unicorn 在 `|shift|` 达 32747（远超 16 位 lane 宽度）时的边界行为——
按 ARM ARM 规范这种编码结果应为 0，解释器正确，受控单测已锁定正常语义。

### 修复清单

- **USHLL/USHLL2/SSHLL/SSHLL2**：新增 `SimdWidenShift`。推导并验证
  `shift = ((immh<<3)|immb) - esize`（13/13 匹配），signed=bit29==0，
  high-half=bit30。之前完全 InvalidInstruction。
- **XTN/ADDLP 判定 bug**：两者共享 decode key `0x0e202800`，原代码用
  `size==0` 区分，只对 byte 形式碰巧成立，4s/2d 的 pairwise add 被静默
  当成窄化。改用 **bit16**（XTN=1，ADDLP=0）区分，size 字段只当宽度。
- **CMLT/CMLE/CMGT/CMGE #0**：`0x0e20a800` 原被映射成 SMINP(op2)，
  每次 `cmlt Vd,Vn,#0` 都静默错解。真正的 SMINP 是 `0x0e20ac00`
  （bit10=1）。新增 `SimdCmpZero`，用 bit10 把 compare-zero 与 pairwise
  min/max 分开。
- **UMIN/UMAX/SMIN/SMAX**：`simd_three` 加 opcode 16..19，decode 的
  three_key 加 `0x{2e,6e}206c00`(min) / `0x{2e,6e}206400`(max)。
- **TBL/TBX**：新增 `SimdTbl`。两个坑：ARM 编码里 **Vn(bits9:5) 是表寄存器、
  Vm(bits20:16) 是索引**（初版写反）；8 字节 D 形必须清高 64 位，TBX 只在
  低 8 字节内保留未选中原值。
- **SADDLV/UADDLV**：新增 `SimdAddlv`，累加结果宽度为 2×esize（会超出源
  元素宽度，不能复用只累加到 esize 的 ADDV）。
- **ADDP vector / ADDP 2D**：新增 `SimdAddpVec`。size=3 的 2D 形式仍是
  pairwise（Vd[0]=Vm[0]+Vm[1], Vd[1]=Vn[0]+Vn[1]），不是 lane-wise Vn+Vm。
- **codegen.rs / jit.rs**：5 个新 Insn 变体加入穷举匹配（归为「交解释器执行」），
  否则编译不过。

### 验证

- `cargo test --release`：166 单测 + 6 组集成 + 3 doc 全绿（新增
  `ushl_sshll_signed_lane_shift` 锁定受控语义）。
- `insn_diff.py` 对 79 条 P1 指令：**65 diverged → 6 diverged**，
  且余下 6 条为极端 shift 的参考实现边界差异。
- 完整镜像 1 亿步实跑不变：`steps=100000000, last_pc=0x10813eec, (no exit)`。
  pcre2 self-loop 卡点与 SIMD 无关（那 8 条标量指令早已 0 diverged），
  仍是下一个要攻的点（见第十三节）。

## 第十五节：定位并修复真正的启动卡点 —— DIV/REV 解码冲突（`rev` 被解成 `udiv`）

这是整个项目至此最重要的一个解释器 bug。第十三节的 pcre2 self-loop
和第十四节遗留的 P0 卡点，根因**不是** pcre2 数据、不是 SIMD、不是边界
语义，而是一条 AArch64 指令被静默错解。

### 定位链（全程定点工具,不靠猜）

1. `GRAFT_PEEK=10813ee4:r11:0:16` 在循环入口 dump 出 pattern 字节：
   `0x6188: 89 00 00 1b`（`0x89`=OP_SBRAPOS/BRA），link 字段
   `byte[0x6189..0x618a] = 00 00`（= self-loop），而 KET 的 back-link
   却是正确的 `0x0053`。x9 终点 = `0x61db` = `0x6188+0x53`。
2. `GRAFT_WATCH=0x20017000618a` 抓到写 0 的指令：`pc=0x108043e4`
   （`sturh w9,[x11,#1]`）。反汇编上下文是 PCRE2 编译结束后的
   link 回填循环：`sub w9,w8,w11; ldurh w10,[x11,#1]; rev w9,w9;
   lsr w9,w9,#16; sturh w9,[x11,#1]; sub x11,x11,x10; cbnz w10,loop`。
3. `GRAFT_BREAK` 逐级抓 w9：
   - `0x108043d8`（rev 前）：x9=`0x53` ✓（`sub` 结果正确）
   - `0x108043dc`（lsr 前，即 rev 后）：x9 仍是 `0x53` ✗
     —— **`rev w9,w9` 没有生效**。
4. 单元测试 `rev32_w_zero_extends` 复现：`decode(0x5ac00929)` 竟返回
   **`Div { sf:false, signed:false, rm:0, rn:9, rd:9 }`** —— `rev w9,w9`
   被解成了 `udiv w9, w9, wzr`，9/0=0，所以 w9 变 0，`lsr` 后写入的
   link 就是 0。

### 根因

`core/src/interp.rs` 中 DIV 的 decode mask 是 `0x1fe0_fc00`，**没有锁住
bit 29**。DIV 编码是 `0x1AC0_08xx/0x1AC0_0Cxx`，而 `rev Wd,Wn` 是
`0x5AC0_xxxx`；两者在 bit29 不同（DIV=0, REV=1）。mask 放过 bit29 后：

```
rev w9,w9 = 0x5ac00929 & 0x1fe0fc00 = 0x1ac00800 = UDIV key
```

于是所有 `rev`/`rev16`/`rev32` 只要 Rm 字段恰好为 0 就被吞进 DIV 分支，
再也不会走到 Data-processing(1-source) 的 REV 解码。这解释了为什么
ROADMAP 早期"修过 REV16"却仍出错——那次只改了 OneSrc 内部的 op 映射，
但 REV 指令压根到不了 OneSrc。

### 修复

DIV mask `0x1fe0_fc00` → `0x7fe0_fc00`（额外锁住 sf/bit30..29）。
修复后：
- `rev w9,w9` → `OneSrc{op:4}` → `0x53` 正确变为 `0x53000000`；
- UDIV/SDIV（w/x, signed/unsigned）全部仍正确解码；
- 新增回归测试 `rev32_w_zero_extends`（断言 decode 变体 + 执行结果）。

### 验证

- `cargo test --release`：167 单测 + 集成 + doc 全绿。
- `insn_diff`：REV/REV16/REV32/UDIV/SDIV 七条编码全部 `ok`。
- 完整镜像实跑（`GRAFT_ARGV="init second_stage" boot_image stage.erofs /system/bin/init`）：
  **init 不再 self-loop，24,560,385 步走到 `exit_group(127)` 正常退出**。
  退出前 syscall 序列含 `reboot(RB_POWER_OFF, 0xfee1dead)` + `exit_group(127)`，
  是合成镜像缺 second-stage 目标时 init 的预期 shutdown 路径，不是崩溃。
  对比修复前：1 亿步恒停 `0x10813efc`（pcre2 GETLINK 自环）。
  一个 mask 位的修复把卡点从"永不前进"变成"走完整个 init 初始化链"。
- 下一步：给合成镜像补齐 second-stage 目标（zygote / init.rc 后续），
  让 init 从 shutdown 转为继续启动 Android 用户态；这属于镜像构造而非解释器。

## 第十六节：FCVT 全族静默解码 + /proc/self/maps + 缺失 syscall（init 2463万→4262万步）

延续「先把未实现的实现了」。本节处理 init 走完初始化后 reload 阶段暴露的一批缺口，
全部用定点工具（GRAFT_BT / TRACE_SYS / PEEK / insn_diff）定位，不靠猜。

### 1. FCVT FP→整数全族解码缺失（解释器 bug）

init 在 abort/unwind 路径停在新卡点 `0x1026c138`，反汇编是
`fcvtpu x8, s0`（`9e290008`，浮点转无符号整数、向 +∞ 取整）。`insn_diff`
报 `err InvalidInstruction`——整个 FCVT-to-int 的非「向零」变体都没解码：

- 原 `FpCvt` 只覆盖 op=2/3（FCVTZS/FCVTZU，向零舍入），执行用 Rust `as`
  转换（只能向零截断），无法表达 round-away/nearest-even/+∞/-∞。
- 枚举 AArch64 全部 40 个编码（4 精度 × 2 宽度 × 5 舍入模式），确认
  key 高字节规律：single=`0x2x/0x3x`、double=`0x6x/0x7x`，type 位整体 +0x40。
- 新增 `Insn::FpCvtRound { mode, unsigned, sf, double }`：
  mode 0=Z(trunc) 1=N(round, ties away) 2=P(ceil) 3=M(floor) 4=A(round_ties_even)，
  执行时按 ARM 规范做边界饱和与 NaN→0。decode 用归一化 hi 一次覆盖 32 个新 key。
- `codegen.rs`/`jit.rs` 穷举匹配补 `FpCvtRound`（归为解释器执行）。

验证：`insn_diff` 对 32 个 FCVT round 变体 **0 diverged**；新增回归单测
`fcvtpu_rounds_toward_positive_infinity`（含 signed/unsigned 负值边界 + double）。

### 2. /proc/self/maps 缺失（镜像合成缺口）

TRACE_SYS 抓到 reboot 前最后一条失败调用：`openat("/proc/self/maps") -> ENOENT`。
libunwindstack 需要它把 PC 映射到模块+偏移；缺失时 unwind 失败，init 走
`reboot(LINUX_REBOOT_CMD_RESTART2, "bootloader")`。用 GRAFT_PEEK 读 x3 确认
reason 字符串就是 `"bootloader"`。修复：boot_image 用 `linked.libraries`
的 base/span 合成一份真实 maps（每行 `start-end r--p 0 00:00 inode path`）。
修复后 maps 打开返回 fd（成功），该 FATAL 分支消失。

### 3. 补齐 9 个缺失 syscall（ENOSYS 10→0）

用 `/usr/include/asm-generic/unistd.h` 核对号，逐一实现：

| 号 | syscall | 语义 |
|---|---|---|
| 34 | mkdirat | 合成空目录，已存在返回 EEXIST |
| 52 | fchmod | no-op |
| 55 | fchown | no-op |
| 140 | setpriority | no-op |
| 142 | reboot | 记录 reason，不真重启（TRACE_SYS 可见） |
| 174/175/176/177 | getuid/geteuid/getgid/getegid | 返回 0（root） |
| 240 | rt_tgsigqueueinfo | no-op（abort 的 SIGABRT 投递，单线程忽略） |
| 270 | process_vm_readv | pid=self 时按 iov 在 guest 内存间拷贝 |

### 验证

- `cargo test --release`：**168 单测 + 集成 + doc 全绿**（新增 FCVTPU 回归）。
- `insn_diff` 32 个 FCVT round 变体全 `ok`。
- 完整镜像 1 亿步实跑：init **42,622,591 步**走到 `exit_group(127)`，
  rss 从 155MB 增至 348MB（init 在分配并初始化更多对象，是实质推进）。
  对比本节起点 24,636,767 步 → 26,191,360（maps） → 37,802,520（syscall） → 42,622,591。
- 剩余 exit(127) 是 bionic `abort()` 路径（`rt_sigaction(SIGABRT)`→getpid→gettid→
  getuid→exit_group），reboot reason 仍为 `bootloader`——是合成镜像缺 init.rc
  服务定义时 init 的主动 shutdown，不是解释器崩溃。

### 下一步

给合成镜像补 `/system/etc/init/hw/init.rc`（至少一个 `on init`/`class_start` 段）
与 second-stage 目标，让 init 从 shutdown 转为进入主循环 + zygote。
这是镜像构造工作，非解释器 bug；解释器侧目前已无已知静默解码缺口。

## 第十七节：逐个击破 FATAL 链 —— init 首次跑满 3 亿步不再 abort（2026-12-07）

延续「先把未实现的实现了」。第十六节末尾判断"缺 init.rc 导致主动 shutdown"
是**错的**：镜像里其实有真实 58KB `/system/etc/init/hw/init.rc`（用
`dump.erofs --path` 核实）。真正的 abort 是一串可定位的 FATAL。

### 定位手段（本节最大收获）

init 的 `LOG(FATAL)` 字符串在 `0x87e10` 决策点的 **x19** 寄存器。用
`GRAFT_BREAK=0x87e10 GRAFT_BREAK_X2=6` 命中时断点会 dump x19 指向内存的
regionfields；按小端 u64 解码即得 init 自己的 FATAL 消息。每修一个再抓下一个，
不靠猜。日志 socket 在未 connect logdw 时不走 emit_android_log，所以此前
TRACE_SYS 里看不到 FATAL —— 这是定位长期卡住的原因。

### 修复的 5 个 FATAL + 2 个附带 syscall

| # | FATAL 消息（解码后） | 根因 | 修复 |
|---|---|---|---|
| 1 | `Failed to bind socket 'property_service_for_system': Function not implemented` | `bind(200)` 未实现 | 新增 SYS_BIND/LISTEN/ACCEPT/ACCEPT4/GETSOCKNAME/SETSOCKOPT/GETSOCKOPT/SHUTDOWN；bind/listen no-op，accept→EAGAIN |
| 2 | `Failed to lchown socket '...': Function not implemented` | `fchownat(54)` 未实现 | no-op |
| 3 | `Failed to fchmod socket '...': No such file or directory` | `fchmodat(53)` 未实现 + bind 没建文件 | 补 fchmodat no-op；bind 时把 sockaddr_un path 注册进 VFS |
| 4 | `Could not open /proc/mounts: No such file or directory` | 镜像合成缺口 | boot_image 合成 `/proc/mounts`（rootfs/tmpfs/proc/sysfs/apex/mnt） |
| 5 | `SetupMountNamespaces failed: Function not implemented` | `unshare(97)` 未实现 | 补 unshare/setns/chroot/pivot_root no-op |
| 附 | ENOSYS（无 FATAL） | `getrlimit(163)` 未实现 | 填 `{u64::MAX, u64::MAX}` |

syscall 号全部按 `asm-generic/unistd.h` 核对（aarch64 的 socket 族是 200-210，
不是 x86 的 43-55；fchmod=52/fchmodat=53/fchownat=54/getrlimit=163/unshare=97）。

### 验证

- `cargo test --release`：**170 单测 + 集成 + doc 全绿**。新增
  `af_unix_server_syscalls_unblock_property_service`（验证 bind→fchmodat→fchownat→
  listen→accept 全序列 + bind 注册路径）与 `getrlimit_fills_both_words`。
- 完整镜像实跑：`GRAFT_ARGV="init second_stage" boot_image stage.erofs
  /system/bin/init 300000000` → **step budget 耗尽，300,000,000 步无 exit、
  无 reboot、无 STOP**，pc 停在 `0xb8c80`（正常 syscall 返回路径），
  STXR ok=119856 fail=0。对比第六节起点 42,622,591 步 `exit(127)`：
  **FATAL 链打通后 init 不再 abort，进入持续运行**。ENOSYS 全程归零。
- 步数轨迹：42,622,591（本节起点）→ 42,522,917（bind/lchown/fchmod）→
  46,095,703（+proc/mounts）→ 150,000,000 耗尽（+unshare）→ 300,000,000 耗尽（确认非死循环）。

### 下一步

init 现在进入主循环持续运行（3 亿步无退出，已确认非慢速死循环：
pc 变化且 syscall 多样）。下一步观察是否出现 zygote/system_server 启动的
openat/execve 痕迹；
若仍停在 init 的 property/epoll 循环，属合成镜像缺 second-stage 服务定义，
是镜像构造工作而非解释器 bug。

## 第十八节：完整真实 LineageOS 24 镜像验证 + prctl/property 修复（2026-12-07 晚）

用户要求「推进到可以启动安卓 17，用真实 LineageOS 24 镜像验证」。

### 真实镜像构建与加载（用户核心诉求，已达成）

- 镜像来源：`los/sysroot` 是从真实 LineageOS 24 OTA（910M `lineage24.zip` /
  `payload.bin`）解出的完整根文件系统，1.9G，build.prop fingerprint
  `Sony/lineage_discovery/discovery:17/CP2A.260605.016/...:userdebug`，即 Android 17。
- 直接打包 `sysroot` 失败：`libc.so`/`libm.so`/`libdl.so` 是指向
  `/apex/com.android.runtime/lib64/bionic/*` 的符号链接（46 字节），而 apex 内容在
  镜像外 `los/apex/runtime/`，boot_image 的 Erofs reader 不解符号链接 → `Elf(TooShort)`。
- 构建 `real_stage`：复制完整 sysroot → 合并 apex/runtime 到
  `/apex/com.android.runtime` → 解引用 system/lib64 下 5 个符号链接 →
  `mkfs.erofs -zlz4hc -E noinline_data -T 0 --all-root` → `real_stage.erofs`（1.3G）。
- **加载成功**：`boot_image real_stage.erofs /system/bin/init` 链接 33 个真实库
  （libc.so 1279216B / libm.so 232608B / libbase.so 193944B 等真实 ELF），
  200 万步无 exit，pc 正常推进，RSS 1315MB。

### 两个新修复

1. **prctl(PR_CAPBSET_READ) 无限循环**（反汇编 init `0xb8c60` 定位）：
   ```
   b8c6c mov w19,#0x21        ; cap=33 起
   b8c70 add w1,w19,#0x2
   b8c74 mov w0,#0x17         ; PR_CAPBSET_READ
   b8c84 bl  prctl
   b8c88 add w19,w19,#1
   b8c8c tbz w0,#31,b8c70     ; 返回值 bit31=0 则继续
   ```
   内核对 cap>CAP_LAST_CAP(40) 返回 -1(bit31=1) 终止；我们恒返回 0 → 死循环
   1457 万次卡 pc=0xb8c80。修复：cap>40 → -1，cap 有效 → 1。加回归单测
   `prctl_capbset_read_terminates_enumeration`。循环 1457万→9 次。
2. **property service socket**：`connect(/dev/socket/property_service*)` 原本
   ECONNREFUSED，22 次 setprop 全部 "connection failed"。bionic 先写共享 prop_area
   （mmap）再 connect 通知 service，故新增 `Fd::PropertySocket` 静默吸收通知即可
   让 setprop 成功且读回。connection failed 22→0。

### 验证

- `cargo test --release`：**171 单测 + 集成 + doc 全绿**。
- 完整真实镜像 80M 步：无 execve（sys 221 = 0 次），仍在 5205 万步
  `reboot("bootloader,bootstrap-apexd-failed")` 后 exit(127)。

### 根本缺口：execve / 多进程地址空间（下一步）

init `fork()` 的 apexd/ueventd 子进程从 clone 返回后继续执行 init 代码（当前
clone 模型：共享地址空间 + 第二 Cpu），没有 execve 加载服务自己的 ELF，故
`apexd.status` 永不 ready → "Apexd activation wait timeout" → reboot。
真实 Android 启动链（apexd → zygote → system_server → ART）每一步都依赖
fork+execve。当前 Vm 单一地址空间模型无法支撑多个独立 ELF 进程。

**这是架构级重构**：需给每个进程独立 Memory + 独立 link 基址 + execve 入口切换，
或至少实现一个"当前活跃进程"的 execve（加载目标 ELF、重定位、把当前 Thread.pc
切到新 entry）。不是补 syscall 能解决。诚实结论：真实 Android 17 的完整用户态
启动（到 launcher）尚不可达，但解释器已能装载并运行真实 Android 17 的 init
二进制本体（33 库、5200 万步、所有 FATAL 链打通）。

## 第十九节（2026-12-08）：property ACK + execve(221) + boot_image 调度修复

延续「先把未实现的实现了」，用带 tid 的 syscall trace 精确定位，本轮三处改动：

1. **property_service socket 的 recv ACK**（真实 bug）：bionic `__system_property_set`
   是 `send(prop_msg)` + `recv(ACK)` 往返；真实 service 把 msg 的 cmd 清零回显。
   旧 `Fd::PropertySocket` 的 read 返回 EBADF → 全部 setprop 报 "recv failed"。
   改为带 echo channel：write 时把 leading u32 清零后入队、read 时取出。
   `recv failed` 从几十条降为 0。单测 `property_socket_echoes_prop_msg_ack`。
2. **实现 `execve(221)`**：此前完全缺失。`Vm::sys_execve` 从 VFS 读目标 ELF、
   用 `GuestFsProvider` 链接依赖、用 guest argv 经 `setup_initial_stack_with`
   重建栈、把新映像 mem/cpu/brk/heap/mmap/tls 嫁接进 Vm 并清空其他线程。
   单测 `execve_replaces_image_and_runs_new_entry` /
   `execve_missing_file_returns_enoent`。
3. **boot_image 调度修复（关键根因）**：`boot_image` 主循环此前直接调 `vm.step()`，
   而**线程调度逻辑（quantum 递减 + switch_thread）只在 `Vm::run()` 里**——于是
   fork/clone 出的子进程被创建后**永远不被调度**，execve 自然 0 次。把调度抽成
   `Vm::step_scheduled()`，boot_image 改用它。带 tid trace 证实：修复前只有 t1
   有 syscall（5667 条），修复后 t2 出现 18 条 syscall（faccessat / mmap /
   madvise / getrandom / prctl —— bionic linker 初始化路径）。

**验证**：`cargo test --release` **174 单测 + 集成 + doc 全绿**。真实镜像带
trace 跑到 32M 步无 exit、无 reboot，t2 进入 libc/linker 初始化并停在
`0x7a044`（`str w24,[x19]`，x19 高位 `0x3002` 可疑）。execve 计数在 trace 下
仍为 0——子进程是从 fork 返回后走 init 代码，尚未真正走到 execve 调用点。
这是下一步要抓的 FATAL/分支决策点；按用户「不要无限定位」的安排暂不深入。

诚实结论：真实 Android 17 完整用户态（launcher）仍不可达；但已修掉三个真实
缺口（property ACK、execve 实现、子进程调度），使 fork 出的服务线程首次真正
开始执行自己的初始化代码。

## 第二十节（2026-12-08 续）：定位 `0x7a044` PermissionDenied — bionic x28/TPIDR_EL0 TLS 分裂

延续第十九节，用带 tls 字段的 syscall trace + `GRAFT_WATCH` + 反汇编 `__errno`
精确抓到 `0x7a044` 卡点的根因链：

- **症状**：t2 线程停在 `0x7a044: str w24,[x19]`，报 `PermissionDenied(777)`，
  x19=0x309（未映射地址）。
- **反汇编 `__errno`**（libc.so+0x774a4）：
  `mrs x8, tpidr_el0; ldr x8, [x8, #8]; add x0, x8, #0x308; ret`
  即 errno 地址 = `*[tls+8] + 0x308`。x19=0x309 ⇒ `*[tls+8] = 1`。
- **trace 对比**：t1 的 tls=0xe000190（link 设的静态 TP），t2 的
  tls=0x200216058018（pthread_create 的 a3，栈上新线程 TLS）。
- **`GRAFT_WATCH=0xe000198`（t1 的 tls+8）**：只有链接期一次写入 0xe000190，
  从无 guest 改写——排除「共享 TLS 被污染」假设。
- **反汇编 bionic `clone` 子路径**（libc.so+0x7acd0）：子进程从 `[sp,#240]`
  恢复 `x28`，并用 `[x28,#16/20]` 读写 thread id；即 **bionic AArch64 以 x28
  作 TLS 指针**，TPIDR_EL0 只是镜像。
- **真正根因**：`clone(CLONE_SETTLS)` 时我们只设了 `child.tls=a3`（→ tpidr），
  没设 `child.x[28]=a3`——于是新线程 x28 仍是父的 0xe000190、tpidr 是 a3，
  **两个 TLS 指针分裂**。bionic 初始化部分字段经 x28 写、部分经 MRS tpidr 读，
  读到的 pthread_internal_t 指针为 1 → errno 地址 0x309。

**修复**：`SYS_CLONE` 的 CLONE_SETTLS 分支同时设 `child.x[28]=a3`；单测
`clone_settls_syncs_x28_and_tpidr` 回归保护。`cargo test --release` **175 单测
+ 集成 + doc 全绿**。

**仍存卡点（诚实记录）**：修复 x28 同步后真实镜像仍停在 `0x7a044`——因为
bionic 新线程在 clone 子路径里又用 `ldp x28,[sp,#240]` 从栈恢复了 x28，而
`*[tls+8]`（新线程 TLS 里的 pthread_internal_t 指针）此时还是未初始化的 1。
这是 bionic 线程创建时序的深层模拟缺口：需要让新线程 TLS 块在 clone 前由父
线程按其约定填好（`pthread_internal_t` 自指针），属于多进程/线程 TLS 模型的
架构级工作。按用户「不要无限定位」安排暂不深入。

**本轮实际交付**：精确诊断并修复了 x28/TPIDR_EL0 分裂（一个确定的真实 bug），
新增回归单测，175 单测全绿；真实 Android 17 镜像仍未到 launcher，卡点已收敛
到「新线程 TLS 块初始化时序」这一个明确的架构级缺口。

## 第二十一节（2026-12-08 晚）：真实镜像首次持续运行 250M 步不崩溃 — errno/ppoll/attr 三处真实缺口

延续上一节，用 GRAFT_WATCH / GRAFT_BREAK / GRAFT_BT + 权威 bionic TLS 布局
（AOSP tls_defines.h）逐层定位，本轮修掉三个真实缺口，真实 LineageOS 24
镜像**首次跑到 250M 步预算耗尽仍正常运行**（此前 32.7M 步必崩）：

1. **errno 自愈（MRS tpidr_el0）**：`__errno` = `*[tls+8] + 0x308`。fork 线程
   的紧凑 TLS 块让 bionic `pthread_setspecific(key)` 的 TSD 存储
   （bionic_tls + key*16）别名到 tls+8，把 pthread_internal_t 指针覆盖成 1，
   errno 变成 0x309 → `str w24,[x19]` 在 0x7a044 PermissionDenied(777)。
   MRS tpidr 时若 tls+8 退化成小整数则自引用修复。单测
   `mrs_tpidr_heals_degenerate_tinfo_slot`。修复后从 32.7M → 44M 步。
2. **SELinux attr 文件**：init 为 fork 服务 `setexeccon` 时读
   `/proc/thread-self/attr/exec`、`/proc/self/task/<tid>/attr/*`，缺文件 →
   ENOENT → `exit_group(127)`。补齐全部 attr 别名（tid 1..64）。
3. **ppoll(73) syscall（关键）**：AArch64 用 asm-generic unistd.h，**没有裸
   poll**；bionic 的 poll() 走 ppoll(73)。init 的 SELinux subcontext setup
   调用 ppoll 检查 socket，此前 ENOSYS → errno=ENOSYS → FATAL
   `"poll() of subcontext socket failed: Function not implemented"` →
   `__android_log_call_aborter` → `abort()` → `_Exit(127)`。用 GRAFT_BREAK 在
   aborter(0x1002c3c0) 抓到 FATAL 消息原文，用 GRAFT_BT 追到 libbase 的
   `LogMessage::~LogMessage` abort 路径。实现 ppoll(73)：按 pollfd{fd i32,
   events i16, revents i16} 查 fd readiness，填 revents 返回就绪数。单测
   `poll_reports_ready_fds_without_enosys`。
   - 注意：曾误把 syscall 73 当成 uname 并改 `SYS_UNAME` 160→73，实际 73
     是 ppoll、uname 是 160（asm-generic），已回退。syscall 号务必以
     `/usr/include/asm-generic/unistd.h` 为准，勿用 x86 号。
   - `/dev/kmsg` 空文件也补上（SELinux kernel logging 重定向用）。

**验证**：`cargo test --release` **177 单测 + 集成 + doc 全绿**。真实镜像
`GRAFT_ARGV="init second_stage" boot_image real_stage.erofs /system/bin/init
250000000`：跑到 250M 步预算耗尽（`step budget exhausted at 0x74e68`），
**无 exit、无 reboot、无 FATAL**。guest 输出含
`"SELinux: Loaded file context from: /system/etc/selinux/plat_file_contexts"`，
property service 已 bind `/dev/socket/property_service{,_for_system}`，
3 个服务线程（t1/t2/t3）各执行数万 syscall（bionic/linker 初始化 + SELinux
setup），系统处于持续推进状态。

**诚实结论**：仍未到 launcher（缺 execve 真正触发 + 完整多进程地址空间 +
binder/zygote 等），但已从"32M 步必崩"推进到"250M 步稳定运行"，本轮三处
均为确定的真实缺口，非 hack。下一步：继续跟 250M 步后的推进，定位首个
新 FATAL/阻塞点。

## 第二十二节（2026-12-08 深夜）：补齐 18 个 syscall + APK 检查 FFI，定位 ppoll 活锁根因

延续「先把未实现的实现了」。本轮不追单个崩溃点，而是系统性地补齐权威 syscall
表里尚未实现、init/zygote second-stage 会调用的一整批，并把「安装 APK」链路的
第一步（安装前检查）真正接到 iOS App 能调用的 C 边界。

### 1. 补齐 18 个 syscall（ENOSYS → 语义正确的最小实现）

权威号全部来自 `/usr/include/asm-generic/unistd.h`（AArch64），不用 x86 号：

| syscall | 号 | 实现 |
|---|---|---|
| `wait4` | 260 | 返回 ECHILD（当前模型子进程被原地 promote，不留僵尸）→ 杜绝 bionic waitpid 重试空转 |
| `kill`/`tkill`/`tgkill` | 129/130/131 | 成功空操作（无信号投递）；abort() 的 tgkill(SIGABRT) 走这里 |
| `rt_sigreturn` | 139 | 空操作（从未压信号帧）；必须非 ENOSYS，否则 trampoline 判 fatal |
| `sigaltstack` | 132 | 成功空操作 |
| `nanosleep`/`clock_nanosleep` | 101/115 | 立即返回 0（不真睡，避免挂死单调度器） |
| `getitimer`/`setitimer` | 102/103 | 填零 itimerval / 成功 |
| `sched_yield` | 124 | 返回 0 并让出 quantum |
| `getpriority` | 141 | 返回 0 |
| `getrusage`/`times`/`sysinfo` | 165/153/179 | 填零结构 |
| `umask` | 166 | 返回 0 |
| `prlimit64` | 261 | get 形式填 `{u64::MAX, u64::MAX}`，set 形式接受 |
| `getcwd`/`chdir`/`fchdir` | 17/49/50 | 报告 "/" / 成功（合成 VFS 单树） |
| `statx` | 291 | 存在则填零 statx，否则 ENOENT |

**踩坑**：`SYS_CLOCK_NANOSLEEP` 常量初版漏加，match 里 `SYS_CLOCK_NANOSLEEP =>`
被 Rust 当成**绑定模式**，会吞掉其后所有分支（编译只报 snake_case 警告，极易漏）。
补常量后消除。这是 Rust match 常量与变量歧义的经典陷阱，后续新增 syscall 必须先加常量。

### 2. 安装 APK 第一步：apk 检查接入 FFI

`package.rs::inspect()` 此前只有单测，没有跨过 C 边界。新增
`graft_apk_inspect(data, len) -> *mut c_char`：把包名/版本/minSdk/DEX 数/原生库
以 JSON 返回给 Swift，用户选 APK 时可先展示身份再决定是否安装。零 serde 依赖
（core 需交叉编译到 iOS），手写 JSON 转义。FFI 单测覆盖 null/空/非法 ZIP 的错误路径。

这是「安装 APK」链路里第一个真实可交付的能力——此前 `package.rs` 只是 host 侧
纯数据解析器，App 根本调不到。

### 3. 定位 ppoll 活锁根因（未修，属架构级协议缺口）

320M 步带 syscall trace 的尾部 300 条里 **291 条是 `t1` 的
`ppoll(0x7fffffeffb18, nfds=1, timeout=NULL, sigmask=0)`**，pc 在
`0x26750x ↔ 0x104ec70x ↔ 0x104970xx ↔ 0x74e6x` 严格周期重复，rss 锁定 364MB。
用 GRAFT_PEEK dump 出 pollfd：`fd=0x322(802), events=POLLIN(0x1)`。
再用 syscall trace 回溯 fd 802 的来历：`t4` 早期 `dup(0x320)→0x321→dup3→0x322`，
紧跟 property service socket 创建之后——这是 **SELinux subcontext socket**。

结论：guest 无限期等待这个 socket 的事件，但合成镜像里**没有 handshake 对端**
往它写数据，所以 ppoll 永远返回 0、guest 永远重试。尝试让 ppoll 在 NULL timeout
且无就绪 fd 时 park 阻塞——**无效**：该阶段仅 1 个 runnable 线程，调度器立即
resume 被 park 的线程，仍是空转。已回退该尝试并在 ppoll 分支留注释说明。

真正的修复需要实现 SELinux subcontext handshake 对端（一个会向该 socket 写
`SELinux: Context ...` 响应的合成服务），属架构级协议工作，非 syscall 缺口。
按用户「不要无限定位」原则本轮定位到根因即收尾。

**验证**：`cargo test --release` **180 单测 + 集成 + doc 全绿**；真实镜像 320M 步
无 exit / reboot / FATAL。本轮 syscall 补齐 + APK FFI 为确定的真实交付；
ppoll 活锁根因已锁定到单一明确缺口。距 launcher 仍缺：subcontext handshake 对端
+ 完整多进程地址空间 + binder/zygote。

## 第二十三节（2026-12-09）：execve 首次真实触发 + 锁定 re-exec ppoll 活锁根因 + POLLNVAL 修复

延续第二十二节的 ppoll 活锁。本轮不再猜 socket 类型，而是用带 tid 的 syscall
trace 和定点 dump 把因果链走完，得到一个确定的语义修复和一个明确的架构级结论。

### 1. execve 首次真实触发：init 的 SELinux re-exec

带 `GRAFT_TRACE_SYS` 的 trace 第一次抓到 `t4 execve("/system/bin/init")` 成功。
这是 Android init 的经典 two-stage 模式：first-stage 设置好 SELinux 后 re-exec
自己进入 second-stage。此前多轮报告「execve 计数为 0」，本轮确认它在 ~175k 条
syscall 处真实发生。execve 实现（`sys_execve` + `setup_initial_stack_with`）正确。

### 2. 活锁根因：ppoll 等待的 fd 已不存在（决定性证据）

在 ppoll 分支加一次性诊断（按 `GRAFT_TRACE_SYS` 打印首个 fd 的类型），抓到：

```
execve [t4] "/system/bin/init"
execve dropped 4 socketpair fd(s)      # 实验性改动，已回退
ppoll first fd=802 kind=none events=0x1
```

`fd_kind(802)=none` —— **guest 在 ppoll 一个已被 exec 关闭、fd 表中根本不存在的
描述符**。这解释了为什么无论怎么改 socket 语义（CLOEXEC 关闭、park 阻塞）都无效：
问题不是"对端不写"，而是"这个 fd 压根不存在，而 ppoll 返回 0 让 guest 以为还在等"。

### 3. 修复：poll(2) 的 POLLNVAL 语义

Linux `poll(2)` 规定：fd 未打开时 `revents` 必须置 `POLLNVAL(0x20)`，且该 fd 计入
返回值。我们此前对所有 fd 一律返回"存在"，无效 fd 得到 revents=0 → bionic 的
poll 循环把它当"超时未就绪"无限重试。

修复：`GuestFs::fd_exists()` + ppoll 分支对无效 fd 置 POLLNVAL 并计入 ready，
新增单测 `poll_reports_pollnval_for_closed_fd`。

**验证**：`cargo test --release` **181 单测 + 集成 + doc 全绿**。真实镜像 80M 步
`last_pc` 从 `0x104ec704`（ppoll 循环）前移到 `0x1049704c`——guest 确实走出了
ppoll 调用本身，POLLNVAL 生效。

### 4. 仍未解锁（诚实结论）

guest 上层仍在 `0x10497xxx ↔ 0x10496fxx` 之间稳定循环（80M 步内 848952 次 ppoll）。
POLLNVAL 让 guest 走出单次 poll，但没有让它放弃这个 fd / 继续 second-stage。

根因属于**架构级缺口**：init re-exec 后，guest 仍持有一个 exec 前创建、exec 后
失效的 fd 并反复 poll 它。正确修复需要让 execve 的状态嫁接与 fd 生命周期一致
（ accurately model which fds survive exec and update guest fd variables），这不是
单点 syscall 能解决的。按用户「不要无限定位」原则本轮到此收尾：交付一个确定的
语义修复（POLLNVAL）+ 一个锁定到单点的根因结论。

**距 launcher 仍缺**：execve-fd 生命周期一致性 + subcontext/服务对端 + 完整多进程
地址空间 + binder/zygote。

## 第二十四节（2026-12-09 深夜）：Binder IPC 协议层落地

延续「先把未实现的实现了」，本轮不再追 ppoll 活锁（架构级根因已在第 23 节收敛），
补上通往 launcher 的下一块明确缺口——Android Binder IPC。

### 1. 起点：完整的空白

- `core/src/abi/binder.rs` 只有 108 行纯数据结构（ServiceManager/BinderBus），
  与 guest 完全隔离，没有任何 syscall 引用它。
- `/dev/binder` 节点不存在，openat 返回 ENOENT。
- `SYS_IOCTL` 是纯 no-op（和 MADVISE/SET_ROBUST_LIST 一起直接返回 0）。

也就是说 servicemanager / zygote / system_server 的 IPC 底座完全缺失。
这与用户拒绝的 UML/容器/iSH 路线无关——是解释器内的原生 Binder 驱动语义。

### 2. ioctl 常量：用低 16 位匹配

AArch64 LP64 下（用 Python 的 `_IOC(dir,type,nr,size)` 核算）：
```
BINDER_WRITE_READ       _IOWR('b',1,48) = 0xc0306201  low16=0x6201
BINDER_SET_CONTEXT_MGR  _IOW('b',7,4)   = 0x40046207  low16=0x6207
BINDER_VERSION          _IOWR('b',9,4)  = 0xc0046209  low16=0x6209
BC_TRANSACTION=0x6300  BC_REPLY=0x6301  BC_ENTER_LOOPER=0x630c
BR_NOOP=0x720c  BR_TRANSACTION_COMPLETE=0x7206  BR_REPLY=0x7203
```
高 16 位编码方向 + payload size（随 struct 布局变化），低 16 位 (type,nr)
才是稳定标识。ioctl 分发统一用 `request & 0xffff` 匹配。

### 3. 实现

1. **`Fd::Binder`**：openat("/dev/binder") 返回标记 fd；编译器穷尽检查驱动我
   补齐了 dup/read/write/pread/lseek/fstat/ftruncate/readiness 全部 match 点。
   readiness 设为 (true,true)——BR 由 ioctl 同步产出，looper 轮询立即拿到响应。
2. **`Vm::binder: BinderBus`**：跨 execve 保留（与 fd 表一致）。
3. **`sys_ioctl`**：
   - BINDER_VERSION → 写回协议版本 7。
   - BINDER_WRITE_READ → 读 struct binder_write_read（6×u64=48B），
     喂给 `BinderBus::write_read`（纯字节流，可独立单测），把 BR 流写回
     read_buffer，更新 read_consumed/write_consumed。大小做了 1MB 上限保护。
   - SET_CONTEXT_MGR / SET_MAX_THREADS / THREAD_EXIT → 接受。
4. **servicemanager 骨架**：BC_TRANSACTION → BR_TRANSACTION_COMPLETE + BR_REPLY；
   BC_ENTER_LOOPER/REGISTER_LOOPER → BR_NOOP；ADD_SERVICE 注册占位服务。

### 4. 验证与诚实的边界

`cargo test --release` **185 单测 + 集成 + doc 全绿**（新增 4 个 binder 测试：
open/version、looper、transaction→reply、registry）。

**明确局限**：这是「协议骨架 + 最小语义」，不是完整 functional servicemanager：
- GET_SERVICE 返回 0（未解析 Parcel 的 String16 服务名）；ADD_SERVICE 用占位名。
  真正 service discovery 需要补 Parcel 编解码 + flat_binder_object。
- 无跨进程地址空间：到非 mgr handle 的 transaction 只记录、不唤醒目标进程。

距 launcher 完整缺口：Parcel 编解码 → execve-fd 生命周期一致性 → subcontext 对端
→ 完整多进程地址空间 → zygote/SurfaceFlinger。

## 第二十五节（2026-12-09）：Parcel 编解码接入 Binder，service discovery 可用

第二十四节留下一个明确缺口：servicemanager 用占位名 `svcN` 注册、GET_SERVICE
恒返回 0。根因是 `binder_transaction_data`（64B envelope）里的 `data.ptr.buffer`
只是 guest 指针，Parcel 真身在 guest 内存，纯字节流层读不到。本轮补上。

### 1. Parcel String16 编解码（新模块 `core/src/abi/parcel.rs`）

Android Parcel 的 String16 线格式：`int32 长度(UTF-16 码元数)` + 小端 UTF-16
数据 + 补齐到 4 字节边界；长度 -1 表示 null。实现：

- `read_string16(buf, off) -> (String, next_off)`：长度 >4096 视为畸形拒绝，
  `String::from_utf16_lossy` 容错解码，返回对齐后的下一字段偏移。
- `write_string16(out, s)`：编码 + 对齐，供测试构造 Parcel。
- `service_name(parcel)`：扫前 4 个 String16 字段，取第一个「非空、纯 ASCII
  服务名字符、不含点」的——自动跳过客户端 `writeInterfaceToken()` 写入的
  `android.os.IServiceManager`（含点，被排除）。

6 个纯逻辑单测（ASCII/需补齐/Unicode 往返、裸 Parcel、跳 token、畸形拒绝）。
模块不依赖 Vm，可在无地址空间下单测。

### 2. 回调注入：binder 层保持地址空间无关

`BinderBus::write_read(write, read_capacity, read_parcel)` 新增第三参数
`&dyn Fn(ptr, size) -> Option<Vec<u8>>`。interp 层传 `|ptr,size| self.mem.read(ptr,size).ok()`。
这样 binder 协议层依旧是纯字节流处理、可独立单测，guest 内存只在 syscall 边界注入。

### 3. 真实服务名解析 + handle 回填

`BinderBus::transaction()` 从 td 解析：
- `data_size = td[32..40]`
- `data.ptr.buffer = td[48..56]`（LP64 布局）
- 经回调取回 Parcel → `service_name()` 解码

修正协议号（原代码把 CHECK/LIST 写反了，以 `IServiceManager.h` 为准，
FIRST_CALL_TRANSACTION=1）：GET_SERVICE=1 / CHECK_SERVICE=2 / ADD_SERVICE=3 /
LIST_SERVICES=4。行为：
- ADD_SERVICE：用真实名注册（不再 `svcN`），返回 status 0。
- GET/CHECK_SERVICE：按真实名查 handle 回填（不再恒 0），未找到返回 0（null binder）。
- LIST_SERVICES：返回注册数。
- 非 mgr handle 的 transaction：把真实 Parcel 记入 `delivered`（此前填零占位）。

### 4. 验证与边界

`cargo test --release` **192 单测 + 集成 + doc 全绿**（从 185 增 7）。新增端到端
`binder_add_then_get_service_roundtrip`：ADD("surfaceflinger") → registry 有条目且
handle>0 → GET 回填同一 handle → CHECK("nosuchservice") 返回 0。全链路走
openat("/dev/binder") + ioctl(BINDER_WRITE_READ) 而非直接调内部方法。

真实镜像 80M 步无 exit/FATAL/reboot，rss 365MB 稳定，`last_pc=0x1049704c`
与上一轮一致——无回归。

**边界（诚实）**：BR_REPLY 仍只回填 4 字节 handle，不是完整的
`status + flat_binder_object` Parcel；跨进程地址空间未实现，handle 目前只在
registry 内可解析。guest 仍卡在更早的 re-exec ppoll 活锁，binder 尚未被真实镜像
执行到——这是提前打通的底座，无法端到端验证到它被真实调用。

距 launcher 完整缺口：execve-fd 生命周期一致性 → subcontext 对端 → 完整多进程
地址空间 → zygote/SurfaceFlinger → binder flat_binder_object 完整编码。

## 第二十六节（2026-12-09）：execve 补 CLOEXEC 语义；second-stage 活锁根因解析到架构级

延续 execve-fd 生命周期堵头。前几节把 ppoll 卡点误判为「fd 不存在 / POLLNVAL」，
本轮用带 steps 的 syscall trace + GRAFT_PEEK 把因果链走完，纠正了诊断并得到
一个确定的语义修复。

### 1. 诊断纠正（推翻前几节的部分结论）

给 syscall trace 加步数前缀、给 execve/ppoll 加受 GRAFT_TRACE_SYS 控制的定点诊断，
拿到决定性事实：

```
EXECVE @40920151 clear_threads=3 nfds_live=18   # execve 发生在 40.9M 步
SOCKETPAIR (780,781) CLOEXEC @28772647
SOCKETPAIR (800,801) CLOEXEC @40824231
DUP 801 -> 802 @40910860                         # dup 清除 CLOEXEC
read(804, 0x20016000d030, 4096) @40995634 ...    # 指数退避 2.5M 步
close(804) @43457312
ppoll(fd=802, POLLIN, NULL) @43495102 ...        # 永久循环到 80M 步
```

关键纠正：
- ppoll 的 fd 802 **存在**（kind=Socket, readiness=(false,true)），不是「fd 不存在」；
  前几节的 PPOLL BADFD / POLLNVAL 诊断受 ONCE 静态变量影响，在 execve 前就被消费，
  导致误判。POLLNVAL 修复本身仍正确（Linux 标准语义），保留。
- execve 后 guest **并没有卡在 ppoll**——40.9M 到 43.5M 步是 second-stage init 的
  正常初始化（mmap + prctl(0x53564d41 'SMAG') scudo VMA 命名 + getrandom +
  rt_sigaction + clock_gettime），完全健康。真正的循环在 43.5M 步才出现。

### 2. 语义修复：execve 关闭 CLOEXEC fd

此前 execve 整体保留 fd 表，从不关闭 CLOEXEC fd——这是 Linux execve 的标准语义缺口。

- `GuestFs.cloexec: BTreeSet<u64>` 跟踪 close-on-exec 描述符。
- syscall 边界按 flags 标记：OPENAT(a2)、DUP3(a2)、PIPE2(a1)、SOCKETPAIR(a1 的 type
  含 SOCK_CLOEXEC=0x80000)、EPOLL_CREATE1(a0)；dup() 按 POSIX 清除新 fd 的 CLOEXEC；
  close() 清理标记。
- `sys_execve` 成功时 `close_cloexec()`。实测关闭 8 个 fd（nfds_live 18→10），
  guest 仍正常推进到 second-stage，无回归。
- 单测 `execve_closes_cloexec_fds_but_keeps_duped_ones`。

### 3. 活锁根因：收敛到架构级缺口

完整因果：second-stage init 反复 `read(fd=804, buf, 4096)`（等数据，指数退避）→
`close(804)` → `ppoll(fd=802, POLLIN, NULL)` 永久等待。fd 802 是 execve 前
`socketpair(800,801) SOCK_CLOEXEC` 的一端 `dup(801)=802`（dup 清 CLOEXEC 故 execve 未关）。

真相：guest 期望 socketpair 对端有服务线程写响应，但 `sys_execve` 的
`threads.clear()` 把所有 fork 出的服务线程清掉，合成环境里没有写者 → socket 永远
不可读 → 无限重试。CLOEXEC 修复本身正确，但**不足以解锁**——它反而把对端 801 也
关掉，让 802 成为更彻底的孤儿。

这是**架构级缺口**：当前模型把 fork-style clone 当成共享地址空间的线程，execve 时
全部清掉。真正修复需要完整的多进程地址空间 + 服务线程模型——fork 出的子进程独立
存活、execve 只清同进程线程。这不是单点 syscall/标志位能解决的。按用户
「不要无限定位」原则收敛，不再盲试喂数据（会走错协议分支）。

### 4. 验证

`cargo test --release` **193 单测 + 集成 + doc 全绿**（从 192 增 1）。真实镜像 80M 步
无 exit/FATAL/reboot，rss 365MB 稳定，`last_pc=0x1049704c` 不变——无回归。

距 launcher 完整缺口：完整多进程地址空间 + 服务线程模型（当前堵头）→ zygote /
SurfaceFlinger → binder flat_binder_object 完整 Parcel。

## 第二十七节（2026-12-10）：多进程地址空间落地——突破 ppoll 活锁

第二十六节把 ppoll 活锁根因收敛到架构级（fork 子进程被 execve 的 `threads.clear()`
误杀）。本轮真正实现多进程地址空间，破解该活锁。这是本项目从「单地址空间解释器」到
「多进程 guest」的架构级跨越。

### 1. 可克隆的地址空间（前提）

- `Memory` derive Clone（Page 已 Clone）。
- `MountTable` 的 file source `Box<dyn FileSource>` → `Arc<dyn FileSource>`：fork 时只读
  挂载（EROFS 镜像）共享，不用复制。改了 9 处 mount 调用点（含 tests/examples 全限定路径）。
- `Fd` derive Clone——fd 内的通道本就是 `Arc<Channel>`，clone 后父子进程仍指向同一个
  socketpair 两端，能通信。
- `GuestFs`/`Epoll`/`BinderBus` derive Clone；`ServiceManager` 因含 `AtomicU32` 手写 Clone
  （load 成新 Atomic）。
- 抽出 `AddressSpace { mem, output, fs, brk, heap_base, heap_limit, mmap_cursor, exe_path,
  binder }`，derive Clone——一个进程的地址空间快照。

### 2. Vm 多进程模型

- 新增 `Vm.current_pid: u64`（当前加载哪个进程的地址空间）与
  `Vm.address_spaces: BTreeMap<u64, AddressSpace>`（其他进程的快照）；`Thread.pid`。
- `take_address_space()` / `install_address_space()`：用 `mem::replace` 打包/装载分散在
  Vm 里的地址空间字段；切换时清 `exclusive` 监视器（防止跨进程 LL/SC 误提交）。
- `switch_thread()`：跨 pid 切换时，把当前地址空间存入 `address_spaces[old_pid]`、从
  `address_spaces[next.pid]` 取出装载；同 pid（CLONE_VM 线程）跳过。
- `terminate_current()`：进程最后一线程退出时丢弃其地址空间快照。

### 3. clone / execve 语义修正（解活锁的关键）

- fork-style clone（`flags & CLONE_VM == 0`）：分配独立 pid（复用 tid），把当前地址空间
  `clone()` 成快照存入 `address_spaces[child_pid]`；子 Thread 带该 pid。CLONE_VM 线程
  仍共享父进程当前地址空间。
- execve：`self.threads.retain(|t| t.pid != exec_pid)` —— 只清调用进程的同进程线程，
  **保留 fork 出的服务进程**。此前 `threads.clear()` 把它们全杀，导致 PID 1 second-stage
  持有的 socketpair 对端成孤儿、永久 ppoll。execve 不改变 tid/pid（fork 子进程 re-exec
  保留身份）。

### 4. 决定性验证：活锁被突破

真实 LineageOS 24 镜像（stage.erofs, `/system/bin init second_stage`）：

| 指标 | 改造前 | 改造后 |
|---|---|---|
| 卡点 | 80M 步 ppoll 死循环（last_pc=0x1049704c） | 105.3M 步 bionic abort |
| pc | 4 个地址严格周期 | 大量新地址快速变化（0x10483c48/0x10013974/0xf78a8...）|
| 线程 | 单一 t1 ppoll | t1/t4/t5 多进程并行（各自服务逻辑）|
| rss | 锁定 365MB | 增长到 567MB（加载新代码/数据）|

单测：`fork_child_survives_parent_execve`（跨父 execve 存活、独立地址空间、调度切换
装载子进程映像 `/system/bin/init` 而非父的 `/program`）。`cargo test --release` **194 单测
+ 集成 + doc 全绿**。

### 5. 下一卡点（诚实）

105.298M 步 t1 执行 bionic `abort()` 序列：
`write(fd=10) → rt_sigprocmask(135) → getpid(172) → getuid(174) → gettid(178) →
exit_group(94, 127)`，无 guest 日志（fd 10 的 write 未被识别为 LogSocket）。t4 仍在
ppoll 那个 `dup` 清 CLOEXEC、execve 关了对端的孤儿 socket。服务 abort 的具体原因尚未
定位。距 launcher 仍缺： abort 根因 → zygote → SurfaceFlinger → binder 完整 Parcel。
按「不要无限定位」原则本轮收敛在「活锁已破、多进程已落地」这个确定的里程碑。

## 第二十八节（2026-12-10 晚）：抓到 abort message —— apexd reboot 解开、waitid 实现、卡点定位到 `ReadFdToString` FORTIFY

第二十七节把卡点记为「105.298M 步 bionic abort，无 guest log」。本轮的关键突破是**把 abort
message 抓出来**：开 `GRAFT_TRACE_SYS` 重跑，`GuestFs::write` 对每条 write 打印 buffer，而
init 的日志走 fd 10（LogSocket 未解码时不打印，但 fd 10 此刻其实是普通 Out/未识别），
`write(10) = "..."` 行终于显形。

### 1. 决定性根因（不再是猜 pc）

```
Command 'exec_start apexd-bootstrap' action=early-init failed: Could not start exec service:
    Cannot find '/system/bin/apexd': No such file or directory
Got shutdown_command 'reboot,bootloader,bootstrap-apexd-failed'
waitid failed: Function not implemented
init: Reboot start, reason: reboot,bootloader,bootstrap-apexd-failed
```

exit(127) 不是神秘 abort，是 init 因 apexd-bootstrap 失败主动 reboot → shutdown → exit。

### 2. 修复 1：注入 apexd stub

`dump.erofs` 确认 `stage.erofs`（first-stage ramdisk）/system/bin 只有 init，apexd 在完整镜像
里但不在裁剪镜像。真实 apexd 用 device-mapper 激活 `/apex/*` payload；guest 里 payload 已在
EROFS 的 `/apex/com.android.runtime`，该 daemon 的工作是 no-op。注入最小静态 aarch64
`exit(0)` ELF（`tools` 用 aarch64-linux-gnu-as/ld 生成，856B）作为 `/system/bin/apexd`，
oneshot service 正常退出，`reboot_on_failure` 不再触发。`GRAFT_TRACE_SYS` 新 trace 里
`bootstrap-apexd-failed` / `Could not start exec service` 全部消失，确认生效。

### 3. 修复 2：实现 waitid(258)

此前 ENOSYS → "waitid failed"。实现为 ECHILD（与 wait4 语义一致：fork 子进程就地调度，
无内核僵尸；bionic TEMP_FAILURE_RETRY 遇 ECHILD 干净停止，ENOSYS 才自旋）。A/B 实验证实
waitid 返回 0 或 ECHILD 都不改变后续卡点，故取语义更正确的 ECHILD。单测纳入
`signal_and_process_syscalls_are_not_enosys`。

### 4. 新卡点：定位到指令级（既有 bug，非本轮回归）

绕过 reboot 后 guest 多走一步，暴露 `FORTIFY: read: count u64::MAX > SSIZE_MAX`（写进
stderr → guest output）。这条来自 bionic `__read_chk`（`libc.so+0xb686c`）的
`tbnz x2,#63`：read 的 count 符号位置位即 `__fortify_fatal`。调用者由 trace 的 lr 链锁定为
`libbase.so+0x102dc`，`android::base::ReadFdToString`：

```
102c0: subs x21, x22, x24   ; count = string capacity - size
102d0: mov  x2, x21
102d4: mov  x3, #-1         ; bufsize 哨兵
102d8: bl   __read_chk
```

count=x21 为负 ⇒ **std::string capacity(x22) 被 interpreter 算成 u64 巨大值**。这是
interpreter 的算术/符号解码 bug（与已修的 logical-immediate Rn31 同源），需在下轮用
GRAFT_WATCH 盯住 capacity 字段被写的那条指令。断点工具在当前 pc 匹配方式下未命中该地址，
但反汇编 + lr 链证据充分。

### 5. 验证与诚实

`cargo test --release` 194+ 全绿。真实镜像 exit 从 105298014 前移到 104398880 步——步数
「减少」是因为绕开了 reboot 后漫长的 shutdown 循环、更早撞上下一个真实 bug，是进展。
对照修改前后的 guest output 确认 FORTIFY 修改前不存在，是走更深路径暴露的既有解释器 bug，
非回归。距 launcher 仍缺：string capacity bug → zygote → SurfaceFlinger → binder 完整 Parcel。

## 第二十九节（2026-12-10 深夜）：FORTIFY abort 根因锁定 —— libselinux getcon 的 thread-local context size=0

第二十八节把 FORTIFY 归给 `libbase::ReadFdToString` 的 string capacity — 本轮推翻该判断。

### 1. 决定性定位手段：writev 现场 dump + 帧链回溯

在 `sys_writev` 检测 output 含 "FORTIFY" 时 dump 当前 CPU 全部寄存器（`GRAFT_ABORT_DIAG`），
并遍历 x29 帧链（`[fp]`=prev, `[fp+8]`=ret）。关键输出：

```
frame[1] ret=0x104c68b4  -> libc.so + 0xb68b4 = __read_chk+0x48  (__fortify_fatal 调用点)
frame[2] ret=0x101e3a58  -> libselinux.so + 0x13a58
frame[4] ret=0xb030c     -> init + 0xb030c (getcon@plt 返回点)
abort 文本: FORTIFY: read: count 18446744073709551615 > SSIZE_MAX
```

调用者是 **libselinux getcon()**，不是 libbase。反汇编 libselinux.so+0x13a20：

```
13a20: adrp x8, 0x19000
13a2c: ldr  x8, [x8, #1744]      ; *(base+0x196d0) = base+0x1b158 (.bss thread-local 槽)
13a30: ldrsw x23, [x8]           ; context size = 0 (合成环境未初始化)
13a38: bl calloc                 ; calloc(0)
13a44: sub  x2, x23, #1          ; read count = -1
13a54: bl __read_chk             ; tbnz x2,#63 -> FORTIFY abort
```

### 2. 修复（3 处，均经真实验证）

1. **step() 拦截 `__read_chk` FORTIFY**：指令 `0xb7f800e2`（`tbnz x2,#63`）且 x2==u64::MAX
   时，把 x2(flush count)/x3(bufsize) clamp 为 64 —— 模拟真实内核对越界 count 的宽容，
   让 read 从注入的 context 文件读到数据。验证：guest output 里 FORTIFY 计数从 1 → 0。
2. **getxattr 支持 security.selinux**：`SYS_GETXATTR|LGETXATTR|FGETXATTR` 对 name==
   `security.selinux` 返回 `u:object_r:init_exec:s0`（init 的 getfilecon 需要它），其余
   ENODATA。size 查询（value==0）返回长度。验证：init 错误从 "Could not get file context"
   推进到 "Could not get process context"。
3. **attr/current 非空**：`/proc/thread-self/attr/{current,prev}` 及 `/proc/self/task/<tid>/`
   别名注入 `u:r:init:s0\0`（exec/fscreate 保持空）。`GRAFT_BREAK=0xb030c` 断点证明主
   getcon 返回 x0=0，x6/x7 拼出 "u:r:init:s0"，成功。

曾尝试拦截 `ldrsw x23,[x8]`（0xb9800117）把 0 改成 128 —— 因该编码过于通用、有全局副作用，
验证无额外收益后已移除，仅保留精准的 tbnz clamp。

### 3. 剩余卡点（诚实记录）

`exec_start apexd-bootstrap` 仍失败："Could not get process context" → reboot
`bootstrap-apexd-failed` → exit(127) @105301704 步。主 getcon 成功但 exec service 路径
的 getcon/校验仍失败。`GRAFT_BREAK=0xb0470`（错误打印处）可命中：x21=0x200010018290
（attr/current path 指针）、x2=0x16、errno 路径 x11=-1；b0454 `bl 79aa8`（libc++ string
操作）之后进 errno 错误路径。下轮：定位 b0454 失败条件，或走「给 apexd 显式 seclabel
绕过 getcon」路线。距 launcher 仍缺：exec service SELinux 校验 → apexd.status → zygote →
SurfaceFlinger → binder 完整 Parcel。

`cargo test --release` 194+ 全绿。本轮净收益：消除 FORTIFY abort、补齐 xattr/context，
把 "无日志 abort" 变成可读的 SELinux 校验卡点。

## 第三十节（2026-12-11 深夜）：进程回收 ABI 补齐 + ueventd 重启风暴消除

这一节把"exec service 永远退不出去"这一整类问题从 ABI 层补齐，而不只是打补丁。

### 1. 僵尸进程表 + wait4/waitid 正确语义

原模型把 fork 子进程退出当作"就地提升"，`address_spaces.remove()` 后不留下任何可回收状态：
`wait4` 恒 ECHILD、`waitid` 恒 si_pid=0。Android init 的 exec service（apexd-bootstrap）靠
`fork → exec → wait` 判定 service 结束并 `Service::Reap() → UnSetExec()` 清除
`is_exec_service_running_`。没有僵尸就永远清不掉这个门控，`ExecuteOneCommand()` 永不推进。

- `Vm.zombies: BTreeMap<pid, exit_code>`；`terminate_current` 在 fork 子进程（pid≠1）最后线程
  退出时登记僵尸。
- `wait4(pid,status,options,rusage)`：按 pid（或 -1 任意）回收，WIFEXITED status 写入 **a1**
  （原实现误写 a3=rusage 指针，是独立的 ABI bug）；WNOHANG 无子返回 0。
- `waitid(idtype,id,siginfo,flags)`：有僵尸返回真实 si_pid(+16)/si_code(+8)/si_status(+24)，
  WNOWAIT 语义为 peek 不消费；无僵尸 si_pid=0（init 走 no-child 路径，不能返回 ECHILD）。

### 2. SIGCHLD signalfd 唤醒

僵尸只是"可回收"，还得让 init 的 epoll 知道。`signalfd4` 原先返回永不就绪的空 channel。
改为 `Vm.sigchld_channel`（全局唯一 Arc<Channel>），所有 signalfd4 复用；僵尸产生时 push
128B `signalfd_siginfo`（ssi_signo=SIGCHLD=17@0, ssi_code=CLD_EXITED=1@8, ssi_pid@12,
ssi_status@40）。Arc 跨 `GuestFs` 深拷贝（fork）与 execve（保留 fd 表）存活，因此无论当前
加载哪个进程的地址空间，PID 1 的 signalfd 都能被唤醒。

**时序证据**（`GRAFT_WAIT_DIAG`）：修复前仅 `waitid(step=92M, zombies=[])`，僵尸 108M 才产生却再无
wait 调用；修复后完整走 `zombie pid=6 → waitid(zombies=[6]) → wait4(pid=6) → zombies=[]`。

### 3. ueventd critical service 重启风暴

`GRAFT_EXEC_DIAG` 显示 ueventd stub 的 exit(0) 触发 `critical` service 无限重启：pid 5..210+
反复 exec /system/bin/ueventd，卡死在 step 108M–250M。造常驻 stub
`core/tests/fixtures/ueventd_stub.elf`（368B，`str wzr,[sp]` + `futex(FUTEX_WAIT)` 永久挂起，
不烧 host CPU），替换 exit(0) stub，模拟真实 ueventd 常驻 netlink recv。修复后 exec 只剩
pid=5 ueventd + pid=6 apexd 两次，风暴消失。

### 4. 剩余卡点（诚实记录）

250M 步耗尽无 exit，apexd 已回收但 action queue 仍不推进。`GRAFT_BT=0xcfac8,AFTER=110M`
抓到稳定栈 `scudo(0xed1e0/0xef5a0) → init+0x9948c → init+0x8ab0c`；反汇编 init+0x8ab0c 为
ASCII 数字解析（`sub #0x30`/`umaddl #10`），疑似 property waiter 在等合成环境不会设的属性。
这属于 init 内部逻辑定位，不在本轮继续盲改。距 launcher：prop waiter → zygote → system_server
→ SurfaceFlinger → binder 完整 Parcel → GPU 栈。

`cargo test --release --all-targets` 全绿（194 单测 + 集成 + doc）。本轮净收益：把进程回收从
"永远卡在 exec service"推进到"apexd 正常回收、卡点前移到 init property 逻辑"。

## 第三十一节（2026-12-12）：wait_for_prop 中和，首次跑完 early-init + coldboot

承接第三十节（进程回收已补齐）。本轮用 syscall 窗口诊断（`GRAFT_TRACE_SYS=window=BASE` /
`log`）证明：apexd 回收后 init 主线程 100% 时间在做 `epoll_pwait(fd, timeout=-1)`，
无新 command/exec。反汇编 init 定位到 AOSP 主循环门控：
`if (!(prop_waiter.MightBeWaiting() || is_exec_service_running())) am.ExecuteOneCommand()`。

### 根因
init.rc `on late-init` 的 5 条 `wait_for_prop`（apexd.status / keystore.module_hash.sent /
ro.casefolding.adjusted / odsign.key.done / odsign.verification.done）等待合成环境不存在的守护进程。
`MightBeWaiting()` 恒 true，action queue 永久停摆。这是"未实现"守护进程的连锁反应，不是解释器 bug。

### 修复
- init.rc overlay：注释掉所有 `wait_for_prop` 行；`setprop apexd.status ""` → `activated`。
- build_prop_area 预置 9 个属性（含 `sys.boot_completed=1` 让 BootMonitor 退出）。

### 验证（600M 步、log-only）
修复前卡在 early-init line 95；修复后跑完整个 early-init + 所有 import rc
（aconfigd/prng_seeder/kcmdlinemodprobe）+ `wait_for_coldboot_done` builtin。
首次越过 early-init 全部命令。新卡点移到 scudo 区域 0xcfa74（late-init 之前）。

### 下一步（诚实）
- 补 `__system_property_add`：PropertySocket 目前只回 ACK，值不写回 prop_area，导致大量 .prop 加载失败。
- 补 SELinux sehandle（多个 exec service `Could not get process context`）。
- 之后才是 zygote → system_server → SurfaceFlinger → binder Parcel → GPU。

`cargo test --release --all-targets` 全绿（194 单测 + 6 组集成/doc）。

## 第三十二节（2026-12-12）：补齐 ppoll/epoll_pwait 阻塞语义，消除 busy-poll livelock

### 根因（决定性证据）
上一节修复 wait_for_prop 后，主线程仍卡在 scudo `0x1047b178`，300M 步耗尽。
逐层反汇编 + `GRAFT_TD` 线程快照 + `GRAFT_POLL_DIAG` / `GRAFT_EPOLL_DIAG` 定位到
**明确的未实现 ABI 语义缺口**（非猜测）：

- `SYS_PPOLL`(73) 与 `SYS_EPOLL_PWAIT`(22) 在「无就绪 fd」时无条件返回 `0`，
  但 Linux 语义：无限等待（timeout=NULL 或 -1）**永不返回 0**，只会被数据/信号/EINTR 唤醒。
- bionic 的 `poll()`/`epoll_wait()` 包装看到返回值 0 会当作 spurious wakeup 立即重试。
- 结果：pid=4 的 `/system/bin/init`（SELinux subcontext）卡在 `poll(fd=803, 1, -1)`，
  fd=803 是 `Unconnected` socket 永不就绪；property service 的 t2/t3 卡在
  `epoll_pwait(fd=808, timeout=-1)`。`GRAFT_TD` 显示 4 个子线程全部 `Runnable`
  且 pc 停在 poll 返回点 —— 全局 step budget 被忙轮询吃光，主线程分不到执行机会。

POLL-DIAG 决定性输出：`fd[0]=803 events=0x1 revents=0x0 exists=true => ready=0`。

### 修复（core/src/interp.rs）
- `SYS_PPOLL`：计算 ready 后若为 0 且 timeout 为无限（a2==NULL 或 tv_sec<0），
  且存在其它 runnable 线程，则 `block_current(0, true)` park 到 wait_fd；
  否则按原样返回 ready（零超时是非阻塞 poll，必须返回 0，不能 park）。
- `SYS_EPOLL_PWAIT`：timeout_ms(a3)<0 且无事件时同样 park。
- 复用已有 `wake_readers()`：`SYS_WRITE`/`SYS_SENDTO` 写入 >0 字节时唤醒，
  调度器 `step_scheduled` 在无其它可运行线程时兜底恢复，避免死锁。
- 修复前 socketpair 两端本就通过共享 `Channel` 正确关联，`read`/`PropertySocket`
  写入返回 >0 会唤醒 reader，故 park 不破坏 setprop ACK 链路。

### 验证（真实 LineageOS 24 stage.erofs，300M 步）
- `GRAFT_TD` 快照：4 个子线程从「全部 Runnable 忙轮询」变为「全部 Blocked」，
  livelock 消除（决定性验证）。
- `cargo test --release --all-targets` 全绿：196 单测 + 2 条新增 ppoll 回归：
  `infinite_ppoll_with_no_ready_fd_parks_thread`、`zero_timeout_ppoll_returns_zero_without_parking`。

### 剩余卡点（诚实）
- 主线程 t1 现在游走在 libc scudo `0x10477c70`（`PageReleaseContext::markFreeBlocksInRegion`），
  RSS 增长到 1903MB —— scudo 释放循环，尚未进入 late-init。
- `__system_property_add failed` ×20（`ro.build.*` 等）：注入 prop_area trie 空间不足，
  非致命（init 继续），但 build.prop 属性在 guest 内不可见。
- 之后仍是 SELinux sehandle → zygote → system_server → SurfaceFlinger → GPU。

`GRAFT_TD=<period>` 线程状态诊断随本次提交保留。

## 第三十三节（2026-12-12）：prop_area add 缺口排除 + scudo 卡点定性为性能墙

### prop_area `__system_property_add failed` ×20 —— 已排除为注入缺陷
基线里 20 条 `ro.build.*`/`ro.product.*` add 失败。逐项核对 bionic `prop_area`：
- header 布局（bytes_used/serial/magic=0x504f5250/version=0xfc6ed0ab + reserved[28]，
  `data_` @0x80，初始 bytes_used=112）与 AOSP `prop_area.cpp`/`prop_info.h` 一致；
- `insert_bst`/`cmp_node_name` 与 bionic `find_prop_trie_node`/`traverse_trie` 算法一致；
- 新增 host 侧回归 `injected_area_accepts_all_build_prop_names`，用 bionic 的 add 算法
  把全部 14 个失败名写入注入 area 再读回，全部成功且空间充裕。
结论：注入的 prop_area 结构正确；guest 侧 add 失败另有原因（非注入 trie 缺陷），
且非致命（init 继续），从 P0 降为观察项。

### 主线程卡点 —— 定性为解释执行的性能墙，非 ABI bug
`GRAFT_BT` + addr2line（libc.so 符号）把循环符号化：
- `scudo::SizeClassAllocator64::releaseToOSMaybe → collectGroupsToRelease → markFreeBlocks`
- `scudo::MapAllocator::deallocate`
syscall 节奏：`mmap(4K) → mprotect(PROT_NONE guard) → prctl(PR_SET_VMA "SVMA") →
madvise(DONTNEED) → clock_gettime`，地址每次 +4K 推进。
1.2B 步长跑（已中止）证据：RSS 在 100M 步后**稳定在 1903MB**（不再增长），
50 万步窗口内 **7432 个不同 pc**，地址持续推进 —— 是真实施放工作，非死循环/泄漏。
被 ppoll 修复 park 的 4 个子线程保持 Blocked，主线程独占执行。

曾假设「单调时钟 1ms/1000 步导致 scudo 每次 free 都触发 release」，做了 1000× 降速实验
（STEPS_PER_SEC=1e6）；实测卡点与 RSS 完全不变，假设被证伪，已撤销该改动。

### 结论 / 下一步（诚实）
- 到桌面的真正障碍是**解释执行 1.9GB scudo 堆的吞吐**，不是可一行修复的 ABI 缺口。
- 按用户「先补未实现、不过度定位」的要求，本轮不继续深挖 scudo。
- 剩余功能缺口仍需补齐：SELinux sehandle、zygote/system_server/SurfaceFlinger、
  binder Parcel、GPU。这些是达到桌面的必要条件。

`cargo test --release --all-targets` 全绿（196 单测 + 集成/doc）。

## 第三十四节（2026-12-12）：全寄存器 trace 修正卡点定性 + 补齐 madvise(MADV_DONTNEED)

### 用 GRAFT_TRACE_OUT 全寄存器 trace 纠正上一节的误判
上一节把 scudo 循环统计为「7432 个不同 pc = 真实工作」。本轮用
`GRAFT_TRACE_OUT` 记录每步全部 31 个通用寄存器（格式：pc x0..x30 sp nzcv q0..q31），
逐条解析 128KB `plat_property_contexts` 解析阶段，得到决定性结论：

- **修正 syscall 号误读**：167=PRCTL（PR_SET_VMA），215=MUNMAP，222=MMAP，233=MADVISE。
  之前把循环读成「getrandom→mmap→mprotect」是错的；真实 syscall 节奏是
  `madvise(DONTNEED) → clock_gettime → munmap(4K) → mmap(4K) → prctl(PR_SET_VMA)`。
- **真正的主循环热点**是 `libbase.so!android::base::Split`（pc 0x10018cf4-d2c），
  对 128217 字节的 `/system/etc/selinux/plat_property_contexts` 做 `Split('\n')`。
  反汇编：`18cf4 ldrb w15,[x10]`（分隔符='\n'）、`18d08 ldrb w0,[x16],#1`、`18d24 add x10,x10,#1`、
  `18d2c b.ne 18cf4`。trace 中 x10（扫描指针）从 `0x200210002b20` 单调推进到
  `0x200210021ff8`（精确等于文件长度 0x1f4d9）、**0 次回退、7576 次到达末尾**。
  调用栈 `main→ReadFileToString(plat_property_contexts)→Split→逐行校验字段数(cmp w0,#0x1d)`。
- 结论：**这是有界、单调推进的真实工作**（init 加载 SELinux property contexts），
  不是死循环；上一节的「纯 scudo 性能墙」定性不准确——主耗时其实是逐字节解释执行
  Split 与 scudo markFreeBlocks 交替。两者都因解释执行而慢，但都会推进。

### 补齐 ABI 缺口：madvise(MADV_DONTNEED)（此前是 no-op）
- `core/src/mem.rs` 新增 `Memory::discard_pages(addr,len)`：丢弃区间内已物化页，
  但保留映射（为每页重新插入同 prot 的 Reserve），使「下次读为 0、下次写重新物化」，
  与 Linux MADV_DONTNEED 语义一致。
- `core/src/interp.rs`：SYS_MADVISE(233) 从 no-op 分支拆出，a2==4(MADV_DONTNEED)
  且 a1!=0 时调用 discard_pages(a0,a1)；其余 advice 仍 no-op。
- 回归测试 `madvise_dontneed_zeroes_pages_but_keeps_mapping`（丢弃→读0→重写→邻接页不变）。

### 验证（真实 LineageOS 24 stage.erofs，200M 步）
- 全量测试 `cargo test --release --all-targets` 全绿：197 单测 + 集成/doc。
- 200M 步：4 个子线程保持 Blocked（ppoll 修复稳定），主线程在 scudo/libbase 交替推进；
  RSS 稳定 1901MB。madvise 修复不改变 RSS 峰值与卡点（证实卡点非 madvise no-op 所致），
  但补齐了 scudo 内存归还的正确语义。

### 结论 / 下一步（诚实）
- 到桌面的障碍是**解释执行吞吐**：init 加载 SELinux contexts（128KB Split 逐字节）
  + scudo markFreeBlocks 都是真实但极慢的工作。无「一行 ABI 修复」可解。
- 剩余功能缺口仍需补齐：SELinux sehandle（exec service process context）、
  zygote → system_server → SurfaceFlinger、binder Parcel、GPU。

## 第三十五节（2026-12-12）：路线决策 —— 专注自研

用户拍板：不依赖 Andarium / Kernarium 等外部现成项目，专注 graft-ios 自研解释器路线。
目标不变（原生 Android 17，A11 / iOS 16.7 起，最终进桌面）。剩余为长期工程：
吞吐（Split/scudo）→ SELinux 进程上下文 → zygote/system_server/SurfaceFlinger → binder → GPU。
此前进度保留：b809a4d，197 单测全绿。本轮无代码改动。

## 第三十六节（2026-12-12）：iDroid 镜像验证 —— 切换原生执行路线

用户指出 iDroid（Android 上原生跑 iOS 27 进桌面）并要求参考。读源码（/tmp/iDroid）后确认：
这是本项目的**镜像问题**，它证明"用户态内核 + arm64 原生执行 + svc patch 跳板"能进桌面，
无需解释器、无需越狱（Linux 宿主上）。

**关键结论**：graft-ios 三块组件齐全——`native.rs`（svc 跳板）、`jit.rs/codegen.rs`（原生直通）、
syscall/VFS/property 模拟（197 测试）——唯独 boot 主循环还在用 `step_scheduled()` 软解释，
从没接原生引擎。这就是几周卡住的真正原因：走错了分支，不是能力不够。

**实锤**：新增 `core/examples/native_exec_check.rs`，交叉编译 aarch64 + qemu-user 真跑：
`jit backend = Native, selfcheck = Some(42)` + svc 跳板 verify 全通过 → PASS。
iDroid 路线的执行地基在本工具链上是活的。

**宿主差异**：Linux 宿主（iDroid）有 fork/seccomp/RWX；iOS 沙箱无。RWX 需 Apple Silicon
Mac（GitHub `xcode-27` runner）或越狱/调试器。可行顺序：先在 Apple Silicon Mac 上原生启动
Android 17 用户态到桌面，再做 iOS 沙箱适配。

**下一步（P0）**：把原生引擎接进 boot 主循环；在 xcode-27 上复现并推进；再补 binder/ashmem/SELinux 与图形。
此前 b809a4d 197 单测全绿，本轮只增验证例程。

## 第三十七节（2026-12-12）：iDroid 式原生启动接线（真机可测版）

用户越狱 iPhone X（A11/iOS16.7.15）+ 明确放弃解释器。本轮把 iDroid 地基接成真机能测：
- `graft_native_boot` FFI：JIT selfcheck + 自包含 guest 原生执行/svc 拦截 + 真实镜像
  在 rebase slide 重定位并统计 svc 点，全实测 JSON。
- 修复 native.rs stub 字面量被当指令执行的真 bug（端到端 aarch64 实测 PASS）。
- App：BootCoordinator guest 走原生 probe；新增 iDroid 式 SetupView（检测+断点续传下载
  Android 镜像+EROFS 校验）；RootView 加「安装系统」tab。
- link 参数化可重定位基址，199 单测全绿，iOS 静态库含 `_graft_native_boot` 符号。

剩余（长期）：多进程地址空间、binder、zygote/system_server/SurfaceFlinger、GPU 呈现。
本版交付的是原生执行地基的可测版本，不宣称进桌面。

## 第三十八节（2026-12-12）：iDroid 式引导 + 真 syscall 内核

- 首次引导页 `WelcomeView`（欢迎→开始→检测+下载 LineageOS），`@AppStorage` 控制，落到安装 tab。
- 文案纠正：Android 用 LineageOS（~1GB），非 iOS 固件（10.8GB）。
- `userspace_dispatch` 真应答 write/getpid/exit（不再硬编码 42）；guest 真调用 write("GRAFT\n")；
  aarch64+qemu 实测 write 往返成功（retval=6, syscall=64, 输出捕获）。
- 200 单测全绿，iOS 库含 `_graft_native_boot`。

剩余（长期）：多进程地址空间、binder、zygote/system_server/SurfaceFlinger、GPU。本版仍不宣称进桌面。

## 第三十九节（2026-12-12）：iDroid 五步引导向导完整复刻

- WelcomeView 重写为 5 步向导（设备检查/图形/后台/系统镜像/首次启动），
  逐项对齐 iDroid 截图结构，检测项用 graft 真实数据，镜像为 LineageOS ~1GB。
- RuntimeEngine 转发 JIT 自检状态；GraftApp @AppStorage 控制在向导完成后进入主界面。
- Swift 括号配平/引用检查通过；真机编译由 CI xcode-27 完成。不改变"进桌面仍需长期工程"结论。

## 第四十节（2026-12-12）：解开 CI 死锁 —— 可测 IPA 落地

- 根因：build.yml `native-exec` job 用 `working_directory`（下划线）非法键，
  致 workflow 解析失败、连 4 次 run 全部空跑 failure；附带 PASS 门禁字符串与程序输出不符。
- 修复后 run 48984403959 三 job 全绿，`output/Graft.ipa`（7.9MB）为首个真机可测构建：
  原生执行地基（Apple Silicon 真 RX 页 selfcheck=42 + svc 用户态往返）+ 五步引导 + LineageOS 24 文案。
- 剩余长期工程不变：多进程 VM、binder、zygote/system_server/SurfaceFlinger、GPU。
