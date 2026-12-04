# 图形栈调研：同类方案对比与 Graft 路线

> 调研日期：2026-12-02，2026-12-05 修订。所有结论来自各项目官方 README / docs 与 Khronos 公告，非推测。
>
> **本文是调研记录，不是实现说明。** Graft 是自研实现，仓库内不含任何第三方运行时源码；
> 下文提到的第三方项目只作为技术事实与取舍依据。Graft 的实际图形决策以
> [ROADMAP.md](../ROADMAP.md) §一 与 `app/Graft/Graphics/GraphicsBackend.swift` 为准。

## 1. 四家图形加速方案对比

| 项目 | GPU 加速路径 | 关键 API 实现 | 依赖/门槛 |
|---|---|---|---|
| **Andarium / Kernarium** | guest Mesa → Virtio-GPU → vhost-user → host Mesa → **KosmicKrisp** → Metal 4 | Vulkan 1.4 (KosmicKrisp)、OpenGL 4.6 / GLES 3.2 (Zink) | **Metal 4 → A14+ / iOS 26+** |
| **Husk（转换层）** | Husk 自称 stand in for GL、Vulkan；提供 JIT | 链接 MoltenVK（commit 明确 "MoltenVK in the clean build"）、用 SPIRV-Cross 打补丁 | iOS 15.5+，需 JIT 或导入证书 |
| **UTM** | QEMU TCG 软件渲染 / SPICE+QXL；macOS 用 Hypervisor.framework | 无 guest GPU 硬件加速 | iOS 15+，iOS 上无硬件 GPU 加速 |
| **twoyi** | 静态 AOT + block interpreter，无硬件 GPU 加速描述 | — | — |

**结论**：真正把 guest GPU 硬件加速做到 Vulkan 1.4 的只有 Andarium，而且它**不用 MoltenVK**。

## 2. Andarium 的 Vulkan / OpenGL / OpenGL ES 到底用什么

来自 `docs/graphics.md` 与 README 原文：

### Vulkan 1.4 —— KosmicKrisp
```
Android Vulkan app
  → Android Vulkan HAL vulkan.virtio.so (Mesa Venus)
  → guest Mesa Venus driver
  → Virtio-GPU / Venus capset + blob resources
  → kernel vhost-user 共享内存 aperture
  → host renderer / Venus path
  → KosmicKrisp (Mesa Vulkan driver) over Metal 4
  → Metal pipeline / MTLTexture → UIKit
```
- Venus 直接暴露 KosmicKrisp 的真实 version / extensions / features / limits，**不注入扩展、不强制版本**。
- guest SPIR-V 进入驱动后：`SPIR-V → NIR → MSL → Metal pipeline`。MSL 文本用 LZFSE 压缩缓存，重建 pipeline 时不再翻译 shader。
- Vulkan scanout 保留原生 Metal texture，不经 Zink。

### OpenGL 4.6 / GLES 3.2 —— Zink（跑在 KosmicKrisp 之上）
```
GLES app → kernarium EGL/GLES → guest Mesa Virgl gallium
  → Virtio-GPU/Virgl → vhost-user → virglrenderer
  → host desktop OpenGL 4.6 core context
  → Mesa Zink (GL→Vulkan) over KosmicKrisp → Metal
```
- GLES 能力来自 Virgl capsets；macOS / A15 iPad 报告 GLES 3.2 + Android extension pack 全套。
- 桌面 OpenGL 4.6：guest Zink over Venus 是 macOS 上 qualified 路径，Virgl path 另有记录。

### 明确不用的东西
> "No Apple GPU product links CGL, OpenGL.framework, EAGL, MoltenVK, a Vulkan loader, or a second ambient libepoxy/virglrenderer family."

- ❌ MoltenVK　❌ ANGLE　❌ Vulkan loader　❌ CGL/EAGL

### 视频（旁路，不走 GPU 翻译）
- H.264 / HEVC 编解码、VP9 解码 → **VideoToolbox**。

### 一句话
**Vulkan → KosmicKrisp；OpenGL/GLES → Zink → KosmicKrisp → Metal。MoltenVK 和 ANGLE 一个都没用。**

## 3. 能不能直接用 Metal 渲染安卓、省掉转译？

### 先纠正一个前提
"省掉 MoltenVK 转译"这件事，Andarium **已经做到了**——它压根没链接 MoltenVK。而且 KosmicKrisp 已通过 Vulkan 1.3 CTS（2025-10）和 Vulkan 1.4 CTS（2026-09），进入 Khronos conformant 清单。Khronos 在 2026-11-25 宣布：弃用 MoltenVK、终止 Vulkan Portability Initiative、推荐 KosmicKrisp。LunarG 报告 KosmicKrisp 相对 1.3 里程碑性能约提升 3 倍。

### "直接 Metal、零转译"做不到，原因有两层

1. **Android 上层说的是 Vulkan/GLES，不是 Metal。** Android 的 SurfaceFlinger、HWUI、Skia、游戏引擎都发 Vulkan/GLES 命令。iOS 只认 Metal。这是两套不同的 API 与 shader 语言（SPIR-V/GLSL vs MSL），中间**必然有一次翻译**——区别只是翻译得多快、多完整。

2. **KosmicKrisp 本身不是"转译层"的通俗形态。** 它用 Mesa 的 NIR 编译器把 SPIR-V 编译成 MSL，再构建 Metal pipeline——这更像一个原生 Vulkan 驱动，只是后端是 Metal 而非物理 GPU。所以它就是目前"Vulkan→Metal"这条路上最快的成熟方案。

### 那"省掉转译"的正确落点是什么

不是干掉翻译层，而是**让 Android 尽量走 Vulkan 这条只翻译一次的短路**：

- ✅ **Vulkan app**：Vulkan → KosmicKrisp → Metal（**翻译 1 次**）
- ⚠️ **GLES app**：GLES → Zink → Vulkan → KosmicKrisp → Metal（**翻译 2 次**，Zink 那次是纯开销）

所以优化方向是：**把 Android 的图形栈尽量压到 Vulkan**（Android 17 本身已在 Skia/HWUI/SurfaceFlinger 大量用 Vulkan），减少 GLES→Vulkan 的那一级。这正是"安卓17用 Vulkan"这个直觉的工程含义。

### 对 Graft 的硬约束：Metal 4 = A14 起步

KosmicKrisp 依赖 **Metal 4**，而 Metal 4 只有 **A14 及以后**的芯片有。这意味着：

- iPhone 17 Pro Max（A19 Pro）/ iOS 26.3 → 可用 KosmicKrisp，Vulkan 1.4 硬件加速成立。
- **iPhone X（A11）/ iOS 16.7 → 没有 Metal 4，KosmicKrisp 用不了**。Andarium 的 GPU 加速路径在 A11 上物理不存在。Husk 的 MoltenVK 路径能覆盖 A11，但 MoltenVK 已被弃用且非 conformant。

## 4. 集合四家优点，Graft 应该取什么

| 优点 | 来源 | Graft 取舍 |
|---|---|---|
| 原生 arm64 内核 + 完整 Android 17 + 120Hz + root | Andarium | 17 Pro Max 基座（GPL-2.0，Metal 4） |
| Vulkan 1.4 → Metal（KosmicKrisp）、VideoToolbox 硬解 | Andarium | 图形/视频直接复用，Vulkan 优先减少 Zink 级 |
| 静态 AOT 编入签名段、企业证书可跑、musttail 尾跳 | twoyi | AOT 地基，Graft M2.7/M2.8 已实现同构直通 |
| 秒开 APK 转换层、iOS16–27 全 JIT（StikDebug 自配对） | Husk | 转换层与 JIT 授权路径 |
| 全系统模拟、SPICE 显示、成熟前端 | UTM | iOS 上仅 TCG 软渲染，不取；前端交互可借鉴 |
| 无虚拟化、A11/iOS16 覆盖、近乎原生 | Graft 自研 | 用户态同构直通（M2.8 固定窗口访存直通） |

**不可调和的一处**：完整 Android 17 的 GPU 加速（KosmicKrisp）要求 Metal 4 → A14+；A11 的 iPhone X 无法获得这条路径。所以"两台设备都近乎原生完整安卓17"在图形这一层就撞墙——不是代码量问题，是 Metal 4 的硬件门槛。

## 5. Graft 图形决策（已落地到 App）

**Graft 是 MoltenVK-only，没有 Vulkan 驱动开关。** 决策依据是上文的硬约束：
需要 Metal 4 的 Vulkan 驱动覆盖不了 A11 / iOS 16，而 A11 是明确的目标设备。

| 层 | 全部设备（A11+ / iOS 16+） |
|---|---|
| OpenGL 4.6 / GLES 3.2 | Mesa Virgl + Zink → **MoltenVK** → Metal |
| Vulkan | **MoltenVK** → Metal |

**所有路径最终都用 Metal 呈现**——Android 只会说 Vulkan/GLES、iOS 只认 Metal，
这次翻译无法省掉；Graft 只是把翻译层固定为 MoltenVK，让老设备也有硬件加速。

实现要点（`app/Graft/Graphics/GraphicsBackend.swift`）：
- `GraphicsResolver.resolve(requested:device:)` 的 effective 后端**恒为 `.moltenVK`**，
  不随设备变化；`requested` 只用于让 UI 显示"已按锁定决策归一"。
- `DeviceGPUClass` 仍按 `hw.machine` 判定硬件（iPhone/iPad ≥ 13 → Metal 4），
  但只用于 UI 展示芯片能力，**不参与后端选择**。
- 用 `ProcessInfo` 读主版本号，不依赖 iOS 26 SDK 符号，保证部署目标 iOS 16.0 可编译。
- `GraphicsLibraryProbe` 在设备上真实 `dlopen()` 每个随包库并读 Mach-O 的 min iOS，
  决策不会被当成"已生效"。
- OpenGL/ES 前端固定 Mesa Virgl + Zink。

## 6. 参考来源

- [Kernarium README](https://github.com/imxieyi/Kernarium) — GPU acceleration: Vulkan 1.4 via KosmicKrisp, OpenGL 4.6 & GLES 3.2 via Zink
- [Kernarium docs/graphics.md](https://github.com/imxieyi/Kernarium/blob/main/docs/graphics.md) — 完整图形路径原文
- [Husk README](https://github.com/Leviidev/Husk) — 转换层 / QEMU 双模、MoltenVK
- [UTM README](https://github.com/utmapp/UTM) — QEMU / SPICE / Hypervisor.framework
- [Khronos 弃用 MoltenVK、推荐 KosmicKrisp（2026-11-25）](https://free-linux.com/articles/kosmickrisp-replaces-moltenvk-vulkan-mac)
