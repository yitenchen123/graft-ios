# Graft 路线图（自研线）

> 方向（用户锁定）：**走我们自己的自研运行时**，不用上游 Andarium 的内核/应用；
> 覆盖 **iOS 16 / A11 及以上**；客体是**真正的 Android 17（LineageOS 24）**；速度**接近原生**。
> 图形：**GL/GLES → Zink → MoltenVK → Metal**，**Vulkan → MoltenVK → Metal**。

## 一、为什么是自研线

- 自研线满足最初的"全速契约"：不虚拟化、不启动 Linux 内核、客体 arm64 同构直通、AOT 为地基、A11/iOS16 起全设备覆盖。
- 上游 Andarium 线用 UML 真内核 + Metal 4 图形栈，物理上只覆盖 iOS 26 / A14+，并且客体用户态是 iSH 式线程解释器；它与"覆盖 A11、接近原生"直接冲突。
- `vendor/kernarium/` 保留为**参考源码**，不参与产品构建。

## 二、里程碑

### M1 — 执行链路 ✅
- [x] ELF64 加载 + AArch64 解释器，真实静态 ELF 跑通（`hello.elf` 输出 `hello`）
- [x] 块解释器（纯数据、零可执行内存，免 JIT 设备可用）+ 256 槽 L1 缓存
- [x] JIT 地基：`movz w0,#42` 自检、AOT 固定窗口直通覆盖率测量

### M2 — 动态链接与重定位（当前阻塞点）
- [ ] 应用 `R_AARCH64_RELATIVE` / `GLOB_DAT` / `JUMP_SLOT` / `ABS64` 重定位
- [ ] 符号绑定到 bionic→Darwin 分派表（`symbols.rs` 三类：Direct / Wrap / Data）
- [ ] 解释器补齐浮点 / SIMD / 原子指令
- **验收**：真实的 Android `libc.so` 能被加载并完成重定位

### M3 — Linux ABI 面
- [ ] bionic 需要的 syscall 全集（文件、内存、信号、线程、epoll、timerfd…）
- [ ] TLS（`TPIDR_EL0` 与 Darwin `TPIDRRO_EL0` 的透明改存）
- **验收**：客体用户态能跑一个多线程 + 文件 IO 的真实程序

### M4 — Android 服务编排
- [ ] Binder（用户态虚拟 Binder）打通 servicemanager / zygote
- [ ] property 区域、futex 优先级继承
- [ ] **init / zygote 启动编排**（今天启动序列停在这里）
- **验收**：启动序列走到"进入桌面"

### M5 — 图形与输入
- [ ] 客体帧缓冲经 Zink → MoltenVK → Metal 呈现到 `CAMetalLayer`
- [ ] 10 点触控事件送进客体输入队列
- [ ] ProMotion 跟随、分辨率协商

### M6 — 镜像与发布
- [ ] 真实 LineageOS 24 `system.erofs` 内置进 IPA（今天内置的是占位镜像，可通过设置页导入替换）
- [ ] AOT 清单随镜像生成（`tools/aotc`）
- [ ] 真机双设备验证（iPhone X / iOS 16.7 与 17 Pro Max / iOS 26.3）

## 三、当前状态

| 能力 | 状态 |
|---|---|
| Rust core（80 单测 + 3 doc） | ✅ |
| iOS App 前端（控制台/应用/设置/诊断） | ✅ |
| 启动序列分阶段真实上报 | ✅（停在 init） |
| 客体 init / zygote | ❌ 未实现 |
| 动态链接重定位 | ❌ 未实现 |
| 图形呈现客体画面 | ❌ 仅有链路与表面 |
| 真 LineageOS 24 镜像 | ❌ 占位镜像，可导入替换 |

## 四、红线

- 不用上游 Andarium 的内核 / 应用 / IPA 冒充"我们的"；`vendor/kernarium/` 只作参考
- 图形只用 Zink + MoltenVK；不引入需要 Metal 4 的后端（那会把 A11/iOS16 排除在外）
- 不把"能编译 / 能组装"当成"能进系统"；启动停在哪一步就报哪一步
- CI 不签名，签名在装机时做
- 设备覆盖以 A11 / iOS 16 为底线，不因新设备而放弃老设备
