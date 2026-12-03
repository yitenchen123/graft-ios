# Graft 目标与执行过程（用户要求锁定版）

> 本文件是权威锚点。每次推进前对照它，避免跑偏到"好写但不在目标上"的活。
> 最后更新：2026-12-03（晚，路线转向）。所有条目来自用户逐轮明确的指令与纠正。
>
> **重大转向（12-03 晚）**：用户决定"现在走 Andarium 那条线，效率和稳定性、兼容性第一"，
> OpenGL/ES 用 Andarium 的 Mesa、Vulkan 用用户上传 zip 里的已签名 libMoltenVK.dylib，
> MC Java 用 ZL2 内置安卓一并 AOT、**M3（自研 DEX/ART）砍掉**，
> 里程碑重设、**硬截止 12-04 17:00 交付"能进系统"的那一版**。
> 详见 ROADMAP.md（已按此重写）。下方旧条目中与转向冲突的，以 ROADMAP.md 为准。

## 一、用户要求（逐条锁定，不可自行改写）

| # | 要求 | 状态 |
|---|---|---|
| 1 | 目标是**我们的**（Graft 自研代码），不是套上游 Andarium IPA 冒充 | 锁定 |
| 2 | CI **不做**企业证书签名，只产 unsigned IPA；签名是**装机时**的事 | 已落地（build.yml 去签名段） |
| 3 | CI 用 GitHub 官方 **`xcode-27` 托管镜像**（不是 self-hosted runner） | 已落地（runs-on: xcode-27） |
| 4 | **只用 MoltenVK**，不用 KosmicKrisp。KosmicKrisp 需 Metal 4，覆盖不了老设备 | 本轮执行 |
| 5 | 图形 dylib（MoltenVK / Zink 相关）**必须真实放进 App bundle**，不能只有决策逻辑空壳 | 本轮执行 |
| 6 | **不走 EVA**：企业证书签不了 extended-virtual-addressing / increased-memory-limit | 已锁定（entitlements 无 EVA） |
| 7 | 设备覆盖：**老 iPhone X / A11 / iOS 16.7** + 新 **17 Pro Max / A19 / iOS 26.3** | 锁定 |
| 8 | Android 17 用 **LineageOS** 镜像 | 锁定（system.erofs） |
| 9 | 里程碑一路推到 **M5**（进桌面），**不要停**，持续推进 | 进行中 |
| 10 | **不移植 Andarium 到 iOS16**；坚定自研 Graft + MoltenVK-only（用户 12-03 决定） | 锁定 |

## 二、关键事实（已查证，不要再重复调查）

- **KosmicKrisp 不是"不支持 iOS"，是需要 Metal 4**（iOS 26+ / A14+）。上游 Kernarium/Andarium 把它作为 embedded framework 直接链进进程，117 个 Mesa patch + 专属 SPIR-V 设备库，深度绑定，**不适合 iOS16/Metal2，也不符合用户"只用 MoltenVK"的决定**。
- **MoltenVK 官方支持 iOS/Metal**（Metal 2 起，A11/iOS16 可用），有预编译产物 `MoltenVK-ios.tar`（v1.4.2）。Khronos 明确"MoltenVK remains the recommended option for iOS"。
- **Zink**（GLES→Vulkan）跑在 MoltenVK 之上，构成 `GLES 3.2 → Zink → MoltenVK → Metal` 链路。
- **eva-optional**：上游 12-01 已实测无 EVA 可启动（1984 MiB / iPhone 15 Pro Max）。fork 已同步到该版本。
- **Graft 现状**：自研 core 到 M2.8 + M3/M4 groundwork，75 单测 + 3 doc 全过，aarch64-apple-ios 交叉编译通过。M5"进桌面"是本机无法验证的终点（需真机 + 完整 AOSP 镜像）。

## 三、执行过程（重新定，按用户要求排序）

### 阶段 A — MoltenVK-only 图形栈（当前主线）
1. 下载 `MoltenVK-ios.tar`（v1.4.2），解出 `libMoltenVK.dylib` / `MoltenVK.framework`
2. 编写 `tools/fetch-moltenvk.sh`：幂等拉取 + 校验 + 放入 `app/Graft/Frameworks/`
3. 改 `app/project.yml`：`embed frameworks` + 链接搜索路径，让 dylib 真正进 IPA
4. core `graphics.rs`：删除 KosmicKrisp 作为 iOS 后端；决策收敛为"全设备 MoltenVK"
5. Swift `GraphicsBackend.swift`：同步 MoltenVK-only；`MetalDisplay.swift` 保持 Metal device 兼容 A11
6. CI `build.yml`：加一步在构建期拉取 MoltenVK 并 embed，产出含真实 dylib 的 unsigned IPA
7. 验证：解包 IPA 确认 `Payload/Graft.app/Frameworks/libMoltenVK.dylib` 存在

### 阶段 B — 构建与签名链（已基本完成，待真机验证）
- CI：xcode-27 托管 runner → unsigned IPA（已落地）
- 装机：企业证书本地重签 `tools/resign-android17.sh`（用户侧提供证书三件套）
- 免 EVA：entitlements 保持无 EVA

### 阶段 C — 自研 runtime 持续推进（M2.8 → M5，不停止）
- M3：DEX 深度解析（已落地）+ ART/DEX 执行
- M4：图形协商（已落地）+ MoltenVK 真实链接（阶段 A）
- M5：zygote / ActivityManager / SurfaceFlinger 编排 + EROFS overlay + PackageManager（package.rs 已落地为地基）
- 每个提交必须：单测全过 + iOS 交叉编译通过 + 明确标注"本步做到哪，离进桌面还差什么"

### 阶段 D — 镜像（groundwork 已有）
- LineageOS 24 / Android 17 `system.erofs` 内置 bundle，零额外下载
- 真镜像需用户侧提供或用 `tools/image/build-rootfs.sh` 长时间构建

## 四、今天（12-03）可交付的边界

- **能交付**：阶段 A 全部（真实 MoltenVK dylib 入包 + MoltenVK-only 决策 + CI embed），阶段 C 的可验证增量。
- **今天做不到**：自研 Graft 真正进 Android 桌面（M5 终点）——这是工程量与真机/镜像依赖，不是态度问题。会持续推进，不假装完成。

## 五、红线（用户反复纠正过的，别再犯）

- 不要拿上游 Andarium IPA 重签冒充"我们的"
- 不要把"CI 签名"当成交付（签名在装机时）
- 不要把 KosmicKrisp 说成"不支持 iOS"（真相是需要 Metal 4）
- 不要说 xcode-27 需要 self-hosted runner（它是 GitHub 托管镜像）
- 不要把"能测的零散代码"当"里程碑完成"（75 测试 ≠ M5 进桌面）
- 不要在用户说"不要停"时停下来问问题；直接按本文件推进
