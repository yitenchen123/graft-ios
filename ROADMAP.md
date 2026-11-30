# Graft 路线图

> 诚实说明：这是数年量级的开源工程。下面按"可验证的里程碑"拆分，每完成一个都有明确产出。
> 当前完成度：**M1（最小执行闭环）✅**。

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

### M2 — 最小 Linux ABI（下一步）
**目标**：让一个静态链接的 ARM64 Linux 二进制跑起来。
- [ ] Binder  userspace 消息总线接通（Mach msg / local socket）
- [ ] property trie 精确构造 + `__system_property_get` 可用
- [ ] futex WAIT/WAKE/PI 完整语义
- [ ] syscall 转发层：文件/内存/线程/时间
- **验收**： toybox `sh` 在客体里执行 `echo`、读写文件

### M3 — ART 与 DEX
**目标**：运行一个纯 Java 的 Android App。
- [ ] 移植 ART 到 iOS（参考 Husk / twoyi platform_art）
- [ ] DEX 校验与加载
- [ ] boot-image OAT 的 AOT 预编译
- **验收**： 一个 "Hello World" APK 显示 TextView

### M4 — 图形栈
**目标**：有画面、能触控。
- [ ] ANGLE (GLES) → MoltenVK → Metal 链路
- [ ] gfxstream / hwcomposer 协议层
- [ ] `MultiTouchBridge` 接通 guest InputReader
- **验收**： 一个 OpenGL 三角形旋转，触控可拖动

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
