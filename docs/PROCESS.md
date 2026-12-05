# Graft 目标与执行过程（用户要求锁定版）

> 本文件是权威锚点。每次推进前对照它，避免跑偏到"好写但不在目标上"的活。
> 最后更新：2026-12-05。所有条目来自用户逐轮明确的指令与纠正。
>
> **方向锁定（12-05，用户明确纠正）**：走**自研线**（`core/` Rust + `app/` Swift）。
> 仓库内**不含任何第三方运行时源码**——`vendor/` 已整体删除，不改造上游项目、不换皮交付。
> 图形栈：OpenGL / GLES 走 Mesa Virgl + Zink（已 patch 的真实二进制随包），
> Vulkan **只用 MoltenVK**。系统镜像目标是 LineageOS 24（Android 17），由自建管线产出。
> 详见 ROADMAP.md。下方旧条目中与本方向冲突的，以 ROADMAP.md 为准。

## 一、用户要求（逐条锁定，不可自行改写）

| # | 要求 | 状态 |
|---|---|---|
| 1 | 目标是**我们的**（Graft 自研代码），仓库内不放第三方运行时源码 | 锁定（12-05 已删 `vendor/`） |
| 2 | CI **不做**企业证书签名，只产 unsigned IPA；签名是**装机时**的事 | 已落地（build.yml 去签名段） |
| 3 | CI 用 GitHub 官方 **`xcode-27` 托管镜像**（不是 self-hosted runner） | 已落地（runs-on: xcode-27） |
| 4 | **只用 MoltenVK**。需要 Metal 4 的 Vulkan 驱动覆盖不了 A11，不引入 | 已落地 |
| 5 | 图形 dylib（MoltenVK / Zink 相关）**必须真实放进 App bundle**，不能只有决策逻辑空壳 | 本轮执行 |
| 6 | **不走 EVA**：企业证书签不了 extended-virtual-addressing / increased-memory-limit | 已锁定（entitlements 无 EVA） |
| 7 | 设备覆盖：**老 iPhone X / A11 / iOS 16.7** + 新 **17 Pro Max / A19 / iOS 26.3** | 锁定 |
| 8 | Android 17 用 **LineageOS** 镜像 | 锁定（system.erofs，自建管线产出） |
| 9 | 里程碑一路推到 **M5**（进桌面），**不要停**，持续推进 | 进行中 |
| 10 | **不引入任何第三方运行时源码**；坚定自研 Graft + MoltenVK-only | 锁定 |

## 二、关键事实（已查证，不要再重复调查）

- **需要 Metal 4 的 Vulkan 驱动不适合本项目**：Metal 4 限 iOS 26+ / A14+，且与 Mesa 深度绑定（117 个专属 patch + 私有 SPIR-V 设备库），**覆盖不了 iOS16 / A11，也不符合"只用 MoltenVK"的决定**。
- **MoltenVK 官方支持 iOS/Metal**（Metal 2 起，A11/iOS16 可用），有预编译产物 `MoltenVK-ios.tar`（v1.4.2）。Khronos 明确"MoltenVK remains the recommended option for iOS"。
- **Zink**（GLES→Vulkan）跑在 MoltenVK 之上，构成 `GLES 3.2 → Zink → MoltenVK → Metal` 链路。
- **不走 EVA**：entitlements 无 `extended-virtual-addressing` / `increased-memory-limit`，企业证书可签。
- **Graft 现状**：自研 core 到 M2.8 + M3/M4 groundwork，97 单测 + 3 doc 测试，aarch64-apple-ios 交叉编译由 CI 验证。M4 已补页级 GuestMemory、mmap/brk 等内存 ABI，以及 RELA 动态重定位（RELATIVE / ABS64 / GLOB_DAT / JUMP_SLOT）；M5"进桌面"是本机无法验证的终点（需真机 + 完整 Android 17 镜像）。

## 三、执行过程（重新定，按用户要求排序）

### 阶段 A — MoltenVK-only 图形栈 ✅
1. `libMoltenVK.dylib` / `MoltenVK.framework` 真实二进制入 `app/Graft/Frameworks/`
2. `tools/patch_graphics.py`：Mesa 二进制 min iOS → 16、Vulkan 驱动依赖 → MoltenVK
3. `tools/fetch-moltenvk.sh`：幂等校验（不联网），CI 与本地共用
4. `app/project.yml`：`embed frameworks` + 链接搜索路径，让 dylib 真正进 IPA
5. core `graphics.rs` + Swift `GraphicsBackend.swift`：决策收敛为"全设备 MoltenVK"
6. `GraphicsLibraryProbe`：设备上真实 `dlopen()` 每个随包库，读 Mach-O min iOS
7. CI `build.yml`：校验图形栈进包且 Vulkan 只走 MoltenVK

### 阶段 B — 构建与签名链（已基本完成，待真机验证）
- CI：xcode-27 托管 runner → unsigned IPA（已落地）
- 装机：本地重签 `tools/sign-enterprise.sh`（用户侧提供证书三件套）
- 免 EVA：entitlements 保持无 EVA

### 阶段 C — 自研 runtime 持续推进（M2.8 → M5，不停止）
- M3：DEX 深度解析（已落地）+ ART/DEX 执行
- M4：图形协商（已落地）+ MoltenVK 真实链接（阶段 A）
- M5：zygote / ActivityManager / SurfaceFlinger 编排 + EROFS overlay + PackageManager（package.rs 已落地为地基）
- 每个提交必须：单测全过 + iOS 交叉编译通过 + 明确标注"本步做到哪，离进桌面还差什么"

### 阶段 D — 镜像（groundwork 已有）
- LineageOS 24 / Android 17 `system.erofs` 内置 bundle，零额外下载
- 真镜像由 `tools/image/build-rootfs.sh` 自建，或经 CI `image_artifact` / `image_url` 注入
- 不依赖任何第三方镜像仓库作为唯一来源

## 四、今天（12-03）可交付的边界

- **能交付**：阶段 A 全部（真实 MoltenVK dylib 入包 + MoltenVK-only 决策 + CI embed），阶段 C 的可验证增量。
- **今天做不到**：自研 Graft 真正进 Android 桌面（M5 终点）——这是工程量与真机/镜像依赖，不是态度问题。会持续推进，不假装完成。

## 五、红线（用户反复纠正过的，别再犯）

- **不要引入或改造任何第三方运行时源码**；仓库里只放自研的 `core/` + `app/`
- 不要把"CI 签名"当成交付（签名在装机时）
- 不要把"需要 Metal 4"说成"不支持 iOS"（真相是覆盖不了 A11）
- 不要说 xcode-27 需要 self-hosted runner（它是 GitHub 托管镜像）
- 不要把"能测的零散代码"当"里程碑完成"（97 测试 ≠ M5 进桌面）
- 不要在用户说"不要停"时停下来问问题；直接按本文件推进
