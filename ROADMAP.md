# Graft 路线图（自研线）

> 本文件是自研线的推进锚点。原则见 [ARCHITECTURE.md](ARCHITECTURE.md) §0「全速契约」：
> 不模拟硬件、不做虚拟化、用户态重建 Linux ABI、AOT 为地基、核心无平台依赖。
>
> **方向锁定（2026-12-04，用户明确纠正）**：走**我们自研的那条线**（`core/` Rust + `app/` Swift），
> 不是改造 Andarium。`vendor/kernarium/` 只是技术参考与 Mesa 图形栈来源。
> 系统镜像用 **LineageOS 24（Android 17）**——与上游 Andarium 同一个镜像。

---

## 一、锁定决策

| 维度 | 决策 |
|---|---|
| 实现主体 | `core/`（Rust 运行时）+ `app/`（Swift 宿主），自研 |
| 内核 | **不启动 Linux 内核**。用户态重建 Linux ABI（syscall / bionic / Binder / property / futex） |
| 执行 | AOT 为地基；JIT 仅作热点叠加；未覆盖代码落解释器 / 块解释器 |
| OpenGL / GLES | **Mesa Virgl + Zink**（真实二进制，min iOS 16.0） |
| Vulkan | **只用 MoltenVK**（真实 dylib，min iOS 15.0，Metal 2 起）。KosmicKrisp 不使用 |
| 系统镜像 | **LineageOS 24（Android 17）**，上游 release 拉取后内置 IPA |
| 部署目标 | **iOS 16.0**，覆盖 **A11（iPhone X）及以上全部设备** |
| EVA | 不依赖。entitlements 无 `extended-virtual-addressing` / `increased-memory-limit` |
| CI | GitHub 托管 `xcode-27` runner，产 **unsigned IPA**（签名在装机时完成） |

### 已明确否定的做法

- ❌ 改造上游 Andarium 的 IPA / bundle id 换皮
- ❌ 改 Andarium 源码（部署目标、图形栈、内核）来交付
- ❌ 用 KosmicKrisp（需 Metal 4，覆盖不了 A11）
- ❌ patch Mesa 的 min iOS / 删上游内核依赖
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
- [x] 75 单测 + 3 doc 测试全过

### M3 — 图形栈与 App 宿主 ✅
- [x] Mesa `MesaEGL` + `MesaGallium`(Zink) 真实二进制随包，min iOS 16.0
- [x] MoltenVK 真实 dylib 随包，min iOS 15.0；MesaGallium 依赖已改指向它
- [x] KosmicKrisp 从链路移除
- [x] 图形协商（`graphics.rs`）：全设备 MoltenVK-only
- [x] App 端真实 `dlopen()` 校验（`GraphicsLibraryProbe`），显示 min iOS 与加载结果
- [x] 全新 SwiftUI 前端（iOS 16 部署目标，无 iOS 17/26 API）
- [x] 启动流水线（`BootCoordinator`）：5 阶段，每阶段实测并如实报告
- [x] 执行实验室（`ExecutionLab`）：UI 可驱动解释器 / 块引擎 / 覆盖率测量
- [x] APK 解析（`package.rs`）+ EROFS 校验（`image.rs`）
- [x] CI：core 测试 → iOS 静态库 → unsigned IPA，含图形栈进包校验

### M4 — 指令集与 ABI 补齐 🔨（当前主线）
- [ ] 解释器补齐：浮点 / SIMD / 原子 / 扩展寄存器
- [ ] 更多 syscall：mmap / mprotect / clone / futex / ioctl / epoll / signal
- [ ] 动态段**重定位实际应用**与符号绑定（当前仅解析）
- [ ] Binder 实际 IPC 实现（当前为数据结构与分派框架）
- [ ] property 区域真实内存布局（`prop_area` / `prop_bt` Trie 只读映射）
- [ ] futex 优先级继承映射到 Darwin pthread condvar
- [ ] 4 KB 客体页 ↔ 16 KB 宿主页错位的软件 TLB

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
| Rust core | `cd core && cargo test`（75 + 3 全过） |
| iOS 交叉编译 | `cargo build --release --target aarch64-apple-ios` |
| 图形库 | App「图形」页 `dlopen()` 实测 + Mach-O min iOS 读取；CI 校验进包且无 KosmicKrisp |
| 执行链 | App「实验室」页跑 `hello.elf` / `syscalls.elf`，看 stdout / 块命中 / 覆盖率 |
| 启动链 | App「启动」页 5 阶段流水线，每阶段实测并如实标注失败原因 |
| IPA | CI 产 unsigned IPA，解包校验 Frameworks + system.erofs |
| 真机进桌面 | **只能在用户侧验证**（沙箱无 iOS 设备 / 无 Xcode） |

---

## 五、红线（反复纠正过，别再犯）

- **不要改 Andarium**。走自研线：`core/` + `app/`。
- 不要把"能组装 / 能编译 / 镜像校验通过"当成"真机进桌面"。
- 不要在 UI 上显示未经验证的能力。占位镜像、缺失编排层必须如实标注。
- 图形只用 MoltenVK，不用 KosmicKrisp；OpenGL/GLES 走 Mesa Zink。
- 真实库必须物理进包并可 `dlopen()`，不能只有决策逻辑空壳。
- CI 不签名；签名在装机时用开发者账号完成。
- 不要停：按本文推进，能到哪到哪并如实说明。
