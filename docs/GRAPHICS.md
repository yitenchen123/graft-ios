# Graft 图形栈

> 调研日期：2026-12-02；定稿：2026-12-04。结论来自各项目官方 README / docs 与 Khronos 公告。

## 1. Graft 的链路（定稿）

```text
OpenGL 4.6 / GLES 3.2  →  Mesa Zink  →  MoltenVK  →  Metal  →  CAMetalLayer
Vulkan                  →  MoltenVK  →  Metal  →  CAMetalLayer
```

- **Zink** 把 GL 与 GLES 统一转成 Vulkan，因此 GL/GLES 只多一次翻译。
- **MoltenVK** 是唯一的 Vulkan → Metal 后端：它走 Metal 2 起，覆盖 **A11 / iOS 16** 到 A19 / iOS 26。
- 呈现面是 `CAMetalLayer`（`app/Graft/Graphics/MetalDisplay.swift`），`CADisplayLink` 跟随 ProMotion 最高 120 Hz。
- 客体帧缓冲尚未接入（见 ROADMAP M5）：今天呈现面只测量刷新率，不画内容。

## 2. 为什么不用 KosmicKrisp

KosmicKrisp 是 Mesa 的 Vulkan 驱动，后端是 Metal，但**需要 Metal 4**：

| 设备 | Metal 4 | KosmicKrisp |
|---|---|---|
| A14+ / iOS 26+（iPhone 12 起、17 Pro Max） | 有 | 可用 |
| A11–A13 / iOS 16–25（iPhone X 等） | 无 | 物理上跑不了 |

Graft 的设备底线是 A11 / iOS 16，所以图形后端必须能在 Metal 2 上工作——只有 MoltenVK 满足。
`core/src/graphics.rs` 保留 Metal 4 能力判定（`metal4_available`）作为事实陈述，但**有效后端恒为 MoltenVK**。

## 3. 视频（旁路，不走 GPU 翻译）

H.264 / HEVC 编解码走 **VideoToolbox**（后续阶段）。

## 4. 实现要点

- `GraphicsResolver.detectDeviceClass()` 读 `hw.machine` + 系统主版本，区分 Metal 4 与 legacy 设备；部署目标 16.0 下不引用 iOS 26 SDK 符号。
- `GraphicsResolver.resolve()` 返回有效后端，UI 只显示**实际生效**的后端，不谎报。
- 打包：`app/Graft/Frameworks/` 内的 `MesaEGL.framework`、`MesaGallium.framework`（Zink）、`libMoltenVK.dylib`、`MoltenVK.framework` 全部物理进 IPA；
  `tools/patch_graphics.py` 负责把 Mesa 的最低系统版本降到 16.0 并把 Vulkan 依赖指向 MoltenVK，CI 逐项校验。

## 5. 参考来源

- [MoltenVK](https://github.com/KhronosGroup/MoltenVK) — Vulkan → Metal，支持 iOS / Metal 2 起
- [Mesa Zink](https://docs.mesa3d.org/drivers/zink.html) — OpenGL → Vulkan
- [KosmicKrisp](https://docs.mesa3d.org/drivers/kosmickrisp.html) — Vulkan → Metal 4（因此不采用）
