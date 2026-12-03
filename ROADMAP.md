# Graft 路线图（按用户全部要求重定）

> 本版于 2026-12-03 重定。此前 M3/M4/M5 的目标是"好写可测"的自选型（DEX 解析 / 后端协商 / APK 元数据），
> 偏离了用户从建仓到今天的真实要求，还混入 MC Java 版等**别的项目**的要求。本版每一条目标都附用户原话锚点，
> 杜绝再次跑偏。
>
> **诚实基线**：测试全绿 ≠ 里程碑达成。只有达到用户可验证的验收（真机进桌面、近乎原生）才算完成。

---

## 一、用户的终极要求（逐条，带原话）

| # | 要求（原话锚点） | 归属里程碑 |
|---|---|---|
| R1 | "几乎可以在 iOS 上运行安卓的软件都不符合我的要求，所以你帮我写一个吧"（建仓动机） | 全局 |
| R2 | "目标是**我们的**"（Graft 自研），不是套上游 Andarium IPA 冒充 | 全局 |
| R3 | "无虚拟化（不用 A16/M1/M2、iOS14-16.3.1 的虚拟化框架，QEMU）" | M0 架构 / M6 |
| R4 | "最大化程度利用硬件！！！把所有可以加快运行速度的东西利用起来，可以达到**近乎原生的速度**运行安卓17" | M2.x / M6 |
| R5 | "企业证书也能跑（AOT），有 JIT 是 AOT+JIT" | M2.6-M2.8 |
| R6 | "直接把安卓17镜像放进 IPA 不用额外下载镜像" | M5 |
| R7 | "支持 A11 及以上、iOS16 及以上" | 全局 / M6 |
| R8 | "集合 Andarium、twoyi、husk、utm 的所有优点" | 全局 |
| R9 | "这个安卓17用 LineageOS（L……os）" | M5 |
| R10 | " OpenGL/ES 和 Andarium 一样，A11 等 Vulkan 用 MoltenVK" + 今天定稿 **MoltenVK-only**（弃 KosmicKrisp） | M4 |
| R11 | "我们的连 KosmicKrisp、MoltenVK、Zink 的 dylib 都没放吧" → 必须真实放进 App bundle | M4 |
| R12 | "CI 不需要企业证书签，那是在手机上安装要" + "GitHub 官方有 xcode 27" | M0 |
| R13 | "无 EVA 权限应该有办法，不一定要 EVA" | M0 架构（用户态 VMA，无 48GiB 固定窗口） |
| R14 | "今天你直接推到 M5 完成…不要停" / "能到哪到哪不要停" | 推进节奏 |
| R15 | "不移植 Andarium 到 iOS16；坚定自研 Graft + MoltenVK-only"（12-03 定稿） | 全局 |

---

## 二、要求 → 里程碑 映射总表

| 里程碑 | 目标一句话（对齐用户要求） | 当前状态 | 离用户验收还差什么 |
|---|---|---|---|
| **M0** 工程骨架 | 自研架构立项：无虚拟化 / 无 EVA / AOT 一等公民 / CI 出 unsigned IPA + xcode-27（R2/R3/R5/R12/R13） | ✅ | — |
| **M1** 执行闭环 | 真实 ARM64 代码跑通（解释器地基） | ✅ | — |
| **M2** 最小 Linux ABI | 静态 ELF 在用户态 ABI 上跑通，不启动 Linux 内核 | ✅ | — |
| **M2.5-M2.8** 原生速度地基 | 块解释 + JIT 自检 + AOT 静态直通 + 固定窗口访存直通（R4/R5） | ✅（地基） | 2852 AOT 单元 + musttail 块链接 + inline TLB 未接 |
| **M3** Java/ART 执行 | 跑一个纯 Java Android App（ART/DEX 真正执行，非仅解析） | 🔨 仅 DEX 解析地基 | ART 移植、boot-image OAT、字节码验证 + 执行 |
| **M4** 图形栈 MoltenVK-only | GLES/Vulkan → MoltenVK → Metal 真链路 + 真实 dylib 进包，A11/iOS16 可用（R10/R11） | 🔨 仅后端协商逻辑 | 拉 MoltenVK dylib 进 bundle、接通 ANGLE/Zink、渲染出画面 |
| **M5** 系统服务 + 完整启动 | LineageOS/Android17 镜像内置，进桌面 + 能导入 APK（R6/R9） | 🔨 仅 EROFS 校验 + APK 解析地基 | zygote/AMS/SurfaceFlinger 编排 + 真镜像 + 真机进桌面 |
| **M6** 近乎原生对齐 | AOT 全量 + 120Hz + root + HAL，把硬件吃满（R4/R7/R8） | ⬜ | 全部性能与特性工作 |

---

## 三、各里程碑（重定后的真实目标与验收）

### M0 — 工程骨架 ✅
**目标（R2/R3/R5/R12/R13）**：确立"我们的"自研路线——用户态重建 Linux ABI，不启动 Linux 内核、不跑 QEMU、不用 Apple 虚拟化框架；AOT 为一等公民（企业证书零 JIT 可跑）；用 48-bit 用户态 VMA 消化客体地址空间，**不依赖 EVA 的 48GiB 固定窗口**；CI 用 GitHub 托管 `xcode-27` 只产 unsigned IPA，签名留到装机时。
- [x] Rust core：双视图内存、符号分派、ELF 解析、VMA/TLB、AOT/JIT 引擎、Binder/property/futex、C FFI
- [x] Swift App 骨架：JIT 探测、AOT 管理、运行时门面、Metal 显示、10 点触控、APK 安装、客体 root
- [x] iOS 16.0 部署目标（覆盖 iPhone X / A11）
- [x] GitHub Actions：core 测试 + aarch64-apple-ios 静态库交叉编译 + unsigned IPA 打包（runner 已从 self-hosted 改为托管 `xcode-27`，签名段已移除）
- [x] entitlements 无 EVA（`extended-virtual-addressing` / `increased-memory-limit` 均不请求）
- **验收**：CI 能稳定产出 unsigned IPA，不再因签名 secrets 缺失而失败 ✅

### M1 — 最小执行闭环 ✅
**目标**：跑通一段真实 ARM64 代码，验证完整执行链路。
- 方向修正：iOS 本身就是 ARM64，客体与宿主同指令集，无需逐指令二进制翻译（binaryen 是 WASM 工具，不适用）。真正缺的是 Linux ABI。
- [x] AArch64 解释器：MOVZ/MOVN/MOVK、ADR/ADRP、ADD/SUB、B/BL/B.cond/CBZ、LDR/STR、RET、SVC
- [x] ELF 加载器、Syscall 转发（write/exit/getpid）、动态段解析、FFI `graft_run_elf()`、可复现固件
- **验收**：真实静态 AArch64 ELF 输出 `hello\n`，exit 0 ✅

### M2 — 最小 Linux ABI ✅
**目标（R3）**：静态链接的 ARM64 Linux 二进制在**用户态 ABI** 上跑起来——不启动 Linux 内核、不虚拟化。
- [x] syscall 转发层 + 用户态 fd 表 `GuestFs` + AArch64 指令子集 + ENOSYS 兜底
- **验收**：`syscalls.elf` 跑通 `brk→openat→read→write→exit`，输出 `M2-OK\n` ✅
- **仍缺**：Binder 完整接通、property trie 精确构造、futex 完整语义、线程/时钟 syscall

### M2.5-M2.8 — 原生速度地基 ✅（对齐 R4/R5）
**目标**：把"最大化利用硬件、近乎原生"从口号变成可量化的原生直通率。
- [x] M2.5 块解释器（免 JIT 设备的快速路径，纯数据零可执行内存）
- [x] M2.6 JIT 地基（ARM64→ARM64 同构直通 + `movz w0,#42` 真实自检，RW→RX split 绝非 RWX）
- [x] M2.7 PC 相对感知 AOT/JIT（修复 ADR/ADRP 假直通，`BlockCoverage` 可量化直通率）
- [x] M2.8 固定窗口访存原生直通（LDR/STR/ADR/ADRP 字节级直通，零边界）
- **验收**：55 单测 + 3 doc 全过；aarch64 host 上真实机器码原生执行返回 84 ✅
- **仍缺**（进 M6）：AOT 单元扩到 2852+、`musttail` 块链接、inline TLB——这是"接近原生"的最后几公里

### M3 — Java/ART 执行 🔨
**目标（R8）**：运行一个纯 Java 的 Android App——这是"集合 Andarium/twoyi/husk 优点"里 ART 那一环。
- [x] DEX 容器解析（header/六表/uleb128/MUTF-8）、method_id→类名/方法名、class_def、code_item、fail-closed Dalvik 操作码解码器
- [ ] DEX 字节码验证器（操作数解码）
- [ ] 移植 ART 到 iOS（参考 Husk / twoyi platform_art）
- [ ] boot-image OAT 的 AOT 预编译
- **当前验收**：真实结构 DEX 能解析出方法/类/code_item/操作码宽度（9 项单测）✅
- **用户验收（未达）**：一个 "Hello World" APK 显示 TextView
- **诚实说明**：DEX 解析只是地基，**不等于 M3 完成**。此前把解析当里程碑是跑偏，现已纠正。

### M4 — 图形栈 MoltenVK-only 🔨
**目标（R10/R11）**：GLES/Vulkan → MoltenVK → Metal 真链路，**只用 MoltenVK**（弃 KosmicKrisp，它需 Metal4 覆盖不了 A11）；图形 dylib 必须真实放进 App bundle，不能只有决策逻辑空壳。
- [x] `core/src/graphics.rs` + Swift 同步：全设备 MoltenVK-only 决策（A11 / iOS16 / Metal2 兼容），FFI 共用同一决策
- [ ] 拉 `MoltenVK-ios.tar`（v1.4.2）→ `tools/fetch-moltenvk.sh` → `app/Graft/Frameworks/`
- [ ] `project.yml` embed frameworks + 链接搜索路径，让 `libMoltenVK.dylib` 真进 IPA
- [ ] CI 构建期拉取并 embed，解包验证 `Payload/Graft.app/Frameworks/libMoltenVK.dylib` 存在
- [ ] ANGLE/Zink 链路接通（GLES 3.2 → Zink → MoltenVK → Metal）
- [ ] gfxstream / hwcomposer 协议层、`MultiTouchBridge` 接通 guest InputReader
- **当前验收**：后端协商纯逻辑 + FFI 单测通过，iOS 交叉编译 OK ✅
- **用户验收（未达）**：一个 OpenGL 三角形旋转，触控可拖动；IPA 内含真实 dylib

### M5 — 系统服务与完整启动 🔨
**目标（R6/R9）**：LineageOS 24 / Android 17 镜像**内置 IPA、零额外下载**，启动系统服务，进桌面 + 能从文件导入 APK。
- [x] EROFS 超级块校验（经典 magic + mkfs≥1.7 v2 布局）+ overlay 挂载规划；占位 EROFS 随 IPA 内置
- [x] `graft_validate_image` / `graft_validate_image_file` / `graft_capabilities` FFI + Swift 接线
- [x] APK（ZIP central directory + AndroidManifest 二进制 XML）解析地基（`package.rs`）
- [ ] zygote / ActivityManager / SurfaceFlinger 启动编排
- [ ] 真实 LineageOS 24 / Android 17 镜像注入（Andarium release 现成 ~1.1GB / AOT 版 ~132MB）
- [ ] 内核态 overlay 真正挂载（当前是规划字符串）
- [ ] PackageManager 安装 APK 接通
- **用户验收（未达）**：真机看到 Android 桌面，能从"文件"导入 APK
- **诚实说明**：EROFS 校验 + APK 解析只是地基，**不等于 M5 完成**。用户明确纠正过"75 测试 ≠ M5 进桌面"。

### M6 — 近乎原生对齐 ⬜
**目标（R4/R7/R8）**：把硬件吃满，达到用户列的最终形态。
- [ ] AOT 单元扩到 2852+、`musttail` 块链接、inline TLB 访存直通
- [ ] ProMotion 120Hz 跟随（Andarium HighRefresh 等价）
- [ ] 客体 scoped root（KernelSU 兼容 API）
- [ ] 硬件 HAL：camera / GPS / vibrator / 手柄（twoyi/utm 优点）
- [ ] 性能对齐：与 Andarium/twoyi/husk/utm 逐项 benchmark
- **用户验收**：游戏可玩、帧率达标、近乎原生、root 可用

---

## 四、设备覆盖（诚实版）

| 里程碑 | 越狱 iPhone X / A11 / iOS16.7 | 17 Pro Max / A19 Pro / iOS26.3 |
|---|---|---|
| M0-M2 | ✅ 解释器链路通用，无需 JIT | ✅ 解释器链路通用 |
| M2.5-M2.8 | ✅ 无沙盒，JIT 天然可用；MoltenVK 覆盖 Metal2 | ✅ 纯 AOT 也可跑；有 JIT 则 AOT+JIT |
| M3-M4 | ✅ MoltenVK-only 专为 A11 设计 | ✅ MoltenVK-only（放弃 KosmicKrisp 是主动取舍） |
| M5-M6 | ⚠️ A11 3GB + 内存带宽受限，近乎原生目标会打折；以"能进系统、跑基础 App"为准 | ✅ A19 Pro + 120Hz 是性能目标机 |

> 关于 A11 的诚实边界：用户要求"支持 A11 / iOS16+"，架构上同构直通天然兼容；但"近乎原生跑完整安卓17"在
> A11 3GB 设备上物理受限，性能目标以 17 Pro Max 为准，A11 以"能进系统 + 基础可用"为准。这与 R7 不矛盾——
> 把能利用的硬件利用起来，但不对 A11 承诺 A19 的帧率。

---

## 五、红线（用户反复纠正过，别再犯）

- 不要拿上游 Andarium IPA 重签冒充"我们的"（R2）
- 不要把"CI 签名"当交付——签名在装机时（R12）
- 不要把 KosmicKrisp 说成"不支持 iOS"（真相是需 Metal4）；但**Graft 按用户定稿只用 MoltenVK**（R10/R15）
- 不要说 xcode-27 需要 self-hosted runner（它是 GitHub 托管镜像）
- 不要把"能测的零散代码"当"里程碑完成"（DEX 解析 ≠ M3，APK 元数据 ≠ M5 进桌面）
- 不要混入 MC Java 版等别的项目要求（那是 Amethyst/DSH 项目的目标，不是 Graft）
- 不要在用户说"不要停"时停下来问问题；按本文推进，能到哪到哪并如实标注

---

## 六、如何参与

每个 milestone 是独立 PR 批次。核心改进许可 MPL-2.0，签名 IPA 可作为 Larger Work 分发。
用户要求锁定版见 `docs/PROCESS.md`，技术约束见 `ARCHITECTURE.md`，EVA 查证见 `docs/EVA-FINDING.md`。
