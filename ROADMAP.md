# Graft 路线图

> 诚实说明：这是数年量级的开源工程。下面按"可验证的里程碑"拆分，每完成一个都有明确产出。
> 当前完成度：**M2（最小 Linux ABI）+ M2.5（无 JIT 块解释器）+ M2.6（JIT 地基 + 自检）+ M2.7（PC 相对感知直通编译器）+ M2.8（固定窗口访存原生直通）+ M3 DEX 解析（method/class/code_item/opcode）+ M4 图形后端协商 + M5 镜像 groundwork ✅**。69 单测 + 3 doc 全过，aarch64-apple-ios 交叉编译通过。
>
> **对齐用户最终要求后的进度**：要求 = 完整安卓17 + 近乎原生 + 无虚拟化（排除 Hypervisor.framework/QEMU，UML 原生内核符合）+ 镜像内置 IPA + A11/iOS16+。当前落在 **M2.8**，终点是 **M6**。唯一能真跑完整安卓17的现成基座是 Andarium/Kernarium（UML + LineageOS24 + AOT + 内置 1.1GB 镜像，GPL-2.0，iOS26+）；Graft 自研用户态引擎到 M6 仍需 M3（ART/DEX）、M4（图形）、M5（系统服务）。iPhone X（A11/3GB/iOS16）物理上无法运行完整安卓17。

## 已完成

### M0 — 工程骨架 ✅
- [x] Rust core：双视图内存、符号分派、ELF 解析、VMA/TLB、AOT/JIT 引擎、Binder/property/futex、C FFI（12 项测试全过）
- [x] `aotc`：扫描 Android ELF、生成 AOT 单元清单（已实测）
- [x] Swift App 骨架：JIT 探测、AOT 管理、运行时门面、Metal 显示、10 点触控、APK 安装、客体 root、双设备签名配置
- [x] iOS 16.0 部署目标（覆盖 iPhone X）
- [x] GitHub Actions：core 测试 + iOS 静态库交叉编译 + IPA 打包

## 进行中 / 下一步

### M1 — 最小执行闭环 ✅
**目标**：跑通一段真实 ARM64 代码，验证完整执行链路。

方向修正：原计划"接入 binaryen 做二进制翻译"不成立——binaryen 是 WASM 工具而非 ARM64 DBT，且 iOS 设备本身就是 ARM64，客体代码与宿主同指令集，无需逐指令翻译。真正缺的是 Linux ABI（syscall/ELF 加载/进程启动）。据此改为构建 AArch64 解释器作为正确性地基（同时也是 iOS 上的 interpreter fallback 路径）。

- [x] AArch64 解释器：MOVZ/MOVN/MOVK、ADR/ADRP、ADD/SUB、B/BL/B.cond/CBZ、LDR/STR、RET、SVC
- [x] ELF 加载器：PT_LOAD 映射 + bss 零填充 + 入口设置（真实固件 `hello.elf`）
- [x] Syscall 转发：write(1/2) 捕获输出、exit、getpid
- [x] 动态段解析：PT_DYNAMIC → DT_NEEDED/DT_STRTAB/DT_RELA（真实固件 `dyn.so`）
- [x] FFI 入口：`graft_run_elf()` → Swift 拿到客体 stdout（20 项单测 + 1 doc 测试全过）
- [x] 可复现固件：`tests/fixtures/make_fixtures.py`
- **验收**：真实静态 AArch64 ELF 调用 `write(1,"hello\n",6)` 经 FFI 输出 `hello\n`，exit 0 ✅
- **仍缺**（留待 M1.5/JIT 阶段）：`xmem` 双视图在 JIT 设备上真正跳入执行；AOT 单元的实际代码生成

### M2 — 最小 Linux ABI ✅（核心部分）
**目标**：让一个静态链接的 ARM64 Linux 二进制跑起来。
- [x] syscall 转发层：`write/read/openat/close/exit/getpid/gettid/brk` + 信号 no-op；未知 syscall 返回 ENOSYS
- [x] 用户态 fd 表 `GuestFs`：stdio 捕获、内存文件、读写光标（可预置客体文件）
- [x] AArch64 解释器补 logical shifted-register（MOV 寄存器别名），修复 XZR vs SP（reg31）
- [x] `Memory::read/write` checked_add 防溢出
- [x] 更完整指令子集与 ENOSYS 兜底（28 项单测 + 1 doc 测试全过）
- **验收**：真实 ARM64 固件 `syscalls.elf` 跑通 `brk→openat→read→write→exit`，输出 `M2-OK\n` ✅
- **仍缺**：Binder userspace 消息总线接通（Mach msg / local socket）、property trie 精确构造与 `__system_property_get`、futex WAIT/WAKE/PI 完整语义、线程/时钟 syscall。这些是让 toybox `sh` 完整跑 `echo` 的后续工作。

### M5 groundwork — 安卓镜像接入 ✅
**目标**：让 App 真正能校验/挂载镜像，并暴露 AOT/JIT 能力。
- [x] EROFS 超级块校验（经典 magic + mkfs≥1.7 的 v2 布局，偏移 1024）+ overlay 挂载规划
- [x] FFI：`graft_validate_image` / `graft_validate_image_file` / `graft_capabilities`（bit0 AOT / bit1 JIT / bit2 解释器）
- [x] Swift `GuestBoot` 真正校验 `system.erofs` 并回报能力位；`RuntimeEngine` 传入引擎位掩码
- [x] `tools/image/build-rootfs.sh`（mkfs.erofs）+ 文档：最小镜像 vs 完整 AOSP 两条路径
- [x] 真实生成的 erofs fixture，校验测试通过
- **仍缺**：完整 AOSP rootfs（数百 MB，需数小时构建）；真正的内核态 overlay 挂载（当前是规划字符串）

### M2.5 — 无 JIT 块解释器 ✅
**目标**：在免 JIT 设备上提供比单步解释快得多的执行路径（复刻 Twoyi `blocks` / Andarium Gadget 思路）。
- [x] `blocks.rs`：把 guest AArch64 预解码成基本块（`DecodedBlock`，纯数据、零可执行内存，天然过审）
- [x] 256 槽 L1 解码缓存（FIFO 驱逐）+ block 尾链接统计，命中即跳过重复 fetch/decode
- [x] 共享执行内核：从 `Vm::step` 抽出 `exec_one(decoded, pc)`，单步与块执行语义零漂移
- [x] 解释器补 AArch64 ADD/SUB 寄存器指令（真实代码必需）
- [x] FFI `graft_run_elf_block` + Swift `GraftFFI.runELFBlock`（回传 L1 命中/未命中）
- [x] 循环固件验证热路径反复命中缓存；真实 `hello.elf` 经块引擎输出 `hello\n`
- **验收**：`hello.elf` 块解释器输出 `hello\n` exit 0；热循环 `block_hits ≥ 7`（33 单测 + 2 doc 测试全过）✅
- **仍缺**：块级 AOT 身份绑定（命中 AOT 单元直接跳翻译码）、跨块常量传播。这是 M3 之后与 ART 结合时再做。

### M2.6 — JIT 地基与自检（参考 Henge / Husk）✅
**目标**：证明运行时代码生成真实可用，而非伪造地址。
- [x] `jit.rs`：ARM64→ARM64 同构直通。`classify()` 区分原生可直通指令（MOV/ADD/SUB/ADR/逻辑）与必须回退的边界（SVC/分支/访存），`emit_block()` 逐字拷贝直到首个边界
- [x] Henge 式自检：`movz w0,#42; ret` 写入 RX 页并真实调用，返回 42 才算 JIT 可用（aarch64 host 上 mmap RW→mprotect RX，split W^X，绝不是 RWX）
- [x] 三设备授权路径建模：iOS 16.7 越狱（mmap RWX）、iOS 26.3 TXM（调试器 bless）、iOS 27（StikJIT 设备自配对）
- [x] FFI `graft_jit_selfcheck` / `graft_jit_auth_label` / `graft_jit_auth_grants` + Swift `JITManager` 接线（自检为准，路径为辅）
- [x] 验收：41 单测 + 2 doc 测试全过；aarch64 runner 上自检真实执行
- 说明：这是 JIT **地基**（直通 + 自检 + 授权），完整 DBT（访存 inline TLB、分支链、PAC 降级）仍属 M3+ 性能工作

### M2.7 — PC 相对感知的 AOT/JIT 直通编译器 ✅
**目标**：把直通从"仅算术"推进到可量化、地址正确的原生执行路径——这是比 Andarium 用户态解释器更快的根本。
- [x] `codegen.rs`：`NativeKind` 五分类（Verbatim/PcRel/InternalBranch/Return/Boundary）
- [x] 修复 M2.6 遗留 bug：`ADR/ADRP` 曾被误判为无条件直通（PC 相对 → 换到不同 host PC 会算出错误客体地址，是"假直通"）；现在 `jit::classify` 将其判为边界，由 PC 感知编译器重编码
- [x] `relocate_adr`：ADR/ADRP 的 21 位立即数按 guest/host PC 差重编码；溢出则安全回退解释器而非生成错误地址
- [x] 块内分支直通（相对偏移不变）、`BL`/`SVC`/访存保留为边界（待 M3 块链接 + inline TLB）
- [x] `BlockCoverage` + `graft_jit_coverage` FFI + Swift `jitCoverage`：可测量的"原生直通率"，取代口头宣称
- [x] aarch64 host 上真实执行编译块返回 42；`compile_native_block` 暴露给上层
- **验收**：52 单测 + 3 doc 测试全过；aarch64-apple-ios 静态库交叉编译通过 ✅
- **为何关键**：Kernarium/Andarium 已支持 JIT 但用户态仍是 iSH 式解释器，缺的是 AOT（作者称做完快 60–100%）。Graft 的 AOT 静态直通 + 热点 JIT 正是这块，且 syscall 走用户态函数调用、无内核陷出，这是"完整 Android 跑得快"的正确路径。

### M2.8 — 固定窗口访存原生直通 ✅
**目标**：把"吃满硬件"从算术推进到访存——真实代码以内存操作为主，这是逼近原生的关键瓶颈。
- [x] `codegen.rs` 新增 `AddressMode`（FixedWindow / Relocated）
- [x] `is_gpr_memory_op`：按 ARM64 编码位识别 GPR load/store（含 pre/post-index、register offset），不依赖解释器的窄解码
- [x] 固定窗口（AOT，guest VA == host VA，即 Husk/Andarium 映射模型）：LDR/STR/ADR/ADRP 字节级直通，**零边界**；JIT 重定位模式仍保守回退，待 inline TLB
- [x] `compile_block_in` 带显式 mode；`compile_block`/`native_kind` 作为 Relocated 兼容包装，FFI/Swift 签名不变
- [x] 修正 FFI `graft_jit_coverage` 注释与实现不符（原注释称 fixed window 却用保守模式）——现在按 AOT 固定窗口测量真实直通率
- [x] 用 `aarch64-linux-gnu-as` 生成的真实机器码验证：`movz w0,#42; str w0,[sp,#-16]!; ldr w1,[sp]; add; ret`，aarch64 host 上原生执行返回 84
- **验收**：55 单测 + 3 doc 测试全过；aarch64-apple-ios 静态库交叉编译通过 ✅

### M3 — ART 与 DEX（进行中：DEX 解析）
**目标**：运行一个纯 Java 的 Android App。
- [x] `dex.rs` DEX 容器解析：header 校验（magic/endian/size）、string/type/proto/field/method/class 六表偏移、uleb128、MUTF-8 字符串解码、`DexSummary`（5 项单测）
- [x] `method_id_at`/`resolve_method`/`type_descriptor_at`：method_id → 类名 + 方法名
- [x] `class_def_at`：class_def_item（class_idx/flags/superclass/class_data_off）
- [x] `code_item_at`：code_item 头 + insns 流边界校验
- [x] `instruction_width`/`decode_instruction`：fail-closed Dalvik 操作码宽度表（只建模确定格式，未知 → BadOpcode，验证器绝不同步错位）
- [ ] DEX 校验器（结构完整性 + 字节码验证，操作数解码待补）
- [ ] 移植 ART 到 iOS（参考 Husk / twoyi platform_art）
- [ ] boot-image OAT 的 AOT 预编译
- **当前验收**：真实结构 DEX 能解析出方法→类名/方法名、code_item、操作码宽度（9 项单测）✅
- **最终验收**： 一个 "Hello World" APK 显示 TextView

### M4 — 图形栈（进行中：后端协商）
**目标**：有画面、能触控。
- [x] `core/src/graphics.rs`：VulkanBackend/DeviceGPUClass、`classify_device`（iPhone/iPad/Mac model-major → Metal4/Legacy）、`resolve` 协商（A11–A13 上 KosmicKrisp→MoltenVK 回退）、`default_backend`
- [x] FFI：`graft_graphics_classify`/`resolve`/`default_backend`（稳定整数码，Swift 与 core 共用同一决策）
- [ ] ANGLE (GLES) → MoltenVK/KosmicKrisp → Metal 渲染链路接通
- [ ] gfxstream / hwcomposer 协议层
- [ ] `MultiTouchBridge` 接通 guest InputReader
- **当前验收**：设备→后端协商纯逻辑 4 项单测 + FFI 1 项通过，iOS 交叉编译 OK ✅
- **最终验收**： 一个 OpenGL 三角形旋转，触控可拖动

### M5 — 系统服务与完整启动
**目标**：进入 Android 桌面。
- [ ] zygote / ActivityManager / SurfaceFlinger 启动
- [ ] EROFS 只读镜像 + overlay 挂载
- [ ] PackageManager 安装 APK
- **验收**： 看到 Android 桌面，能从"文件"导入 APK

### M6 — 性能与特性对齐
**目标**：接近你列的最终要求。
- [ ] AOT 单元扩到 2852+，`musttail` 块链接
- [ ] ProMotion 120Hz 跟随（Andarium HighRefresh 等价）
- [ ] 客体 scoped root（KernelSU 兼容 API）
- [ ] 硬件 HAL：camera / GPS / vibrator / 手柄
- [ ] MC Java 版：通常是 Java/Swing，需额外 JVM 层或在客体跑 Android 版；此目标需单独评估
- **验收**： 游戏可玩、帧率达标、root 可用

## 设备覆盖时间表

| 里程碑 | 越狱 iPhone X / iOS 16.7 | 17 Pro Max / iOS 26.3 |
|---|---|---|
| M0–M1 | ✅（解释器链路通用，无需 JIT） | ✅（解释器链路通用，无需 JIT） |
| M2 | ✅（无沙盒，JIT 天然可用） | ✅（纯 AOT 路径） |
| M3–M4 | ✅ | ✅（AOT + 可选 JIT） |
| M5–M6 | ✅（A11 性能受限） | ✅（A19 Pro + 120Hz） |

## 为什么这样排

- 先证明**执行链路**（M1），再补**ABI**（M2），否则上层全是空中楼阁——这正是我之前移植 SideInstaller 时踩过的坑（跳过底层验证直接改上层，结果卡在连接层）。
- **AOT 优先**保证 stock iOS 可用，避免重蹈 Andarium 卡 EVA 签名的覆辙。
- 每个里程碑都有**单一可验收目标**，不追求一次做完。

## 如何参与

每个 milestone 都是独立的 PR 批次。核心改进的许可为 MPL-2.0，签名 IPA 可作为 Larger Work 分发。
