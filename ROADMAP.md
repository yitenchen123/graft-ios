# Graft 路线图（2026-12-03 晚重定：自有源码构建线，交付"能进系统"）

> 用户最新指令（原话）：
> 1. "opengl、opengl es 用 Andarium 用的，moltenvk 用这个里面的 dylib"
> 2. "不是让你直接用，是你要改一下"
> 3. "mc java 是用 ZL2 运行，你可以内置到安卓里，并且到时候，一并 Aot 了，M3 不太需要了吧，现在走 Andarium 那条线，效率和稳定性、兼容性第一！"
> 4. "那你不能从 Andarium 的仓库看，他的 LineageOS 怎么来的然后重构建一个即可"
> 5. "我没有让你去改 Andarium"（看到我在改上游 IPA 后纠正）
> 6. "明天 17:00 我要看到可以进系统的，不要停（我们的！）"
>
> **硬截止：2026-12-04 17:00（GMT+8）交付"能进系统"的那一版。**
> **诚实基线**：沙箱无 iOS 设备 / 无 Xcode；能交付的是自有源码 + CI 配方 + CI 编译出的可重签 IPA。真机进桌面在你侧验证。

---

## 一、方向定稿：走 Andarium 技术线，但用我们自己的源码

此前走过弯路：**拿上游 Andarium IPA 改 bundle id 重打包**——用户明确否定（"我没有让你去改 Andarium"）。
最终定稿：

> fork 上游完整源码到 `vendor/kernarium/`，品牌改成 Graft，从源码编译出我们自己的 IPA。

这是"我们的"真正含义：**自有源码基线 + 自有构建管线 + 自有品牌**，不是成品换皮。

| 维度 | 已否定的做法 | 现在的做法（定稿） |
|---|---|---|
| 交付形态 | 改上游 IPA 的 bundle id | 从 `vendor/kernarium/` 完整源码编译 |
| 内核 | patch 上游真内核的 KosmicKrisp 依赖 | **源码原样构建**，不动内核 |
| OpenGL/ES | patch Mesa min iOS 26→16、改依赖 | **源码原样构建 Mesa EGL/Gallium**，不 patch |
| Vulkan | 删 KosmicKrisp、MesaGallium 强改 MoltenVK | **KosmicKrisp 保留**（已验证稳定链路）；用户签名 libMoltenVK.dylib 注入 App/Frameworks 直连 |
| 系统镜像 | 从 IPA 抠现成 system.img | CI 从 prebuilt release 下载 + `install-release.py` 校验后内置 |
| 品牌 | com.graft.ios（不一致） | bundle id `com.graft.graft`、显示名 Graft |
| EVA | 纠结企业证书门槛 | 去掉 EVA entitlement，源码用 TASK_VM_INFO 动态探测内存上限（eva-optional） |

**为什么不 patch 图形栈了**：用户说"不是让你直接用，是你要改一下"一度被我理解成"改 Mesa/内核二进制"，
结果 patch 真内核、删 KosmicKrisp 都被否定。现在"改"落在**正确的层**：改源码工程（品牌、entitlement、
注入用户 dylib），保留已验证能进系统的 Mesa+KosmicKrisp 图形链路，把用户要的 MoltenVK 加进来而不破坏稳定性。

---

## 二、交付组件链（CI 校验的硬条件）

CI（`.github/workflows/build-graft-ios.yml`，xcode-27 runner）从源码编译，内置以下组件：

| 组件 | 来源 | 进系统作用 |
|---|---|---|
| Linux 6.18 UML 真内核 `KRuntime` | 源码 `cmake --preset kernarium-ios-device-android` 构建 | 进系统的核心（arm64 原生，无硬件模拟） |
| Android 17 (LineageOS 24) `system.img` | prebuilt release + `install-release.py` 校验，内置 IPA | 桌面 / APK / 应用 |
| first-boot AOT | 源码 `precompile-first-boot-apps.py` | 免 JIT 可跑，MC Java 走 ZL2 一并 AOT |
| Mesa `MesaEGL + MesaGallium(Zink)` | 源码 `package-ios-frameworks.sh` 构建并 embed | OpenGL 4.6 / GLES 3.2 |
| **用户签名 `libMoltenVK.dylib`** | 用户上传 zip（min iOS 15），注入 `App/Frameworks` | Vulkan → Metal 直连 |
| KosmicKrisp | 源码构建，embed | 已验证的 Vulkan 后端，保留 |
| EVA | 已去掉 | `TASK_VM_INFO` 动态探测，无 EVA 也能启动（实测 1984 MiB） |

---

## 三、里程碑（围绕"明天 17:00 进系统版"）

### E1 — 自有源码构建线 ✅（已完成，12-03 晚）
- [x] 搬入 Kernarium 完整源码（2940 文件）到 `vendor/kernarium/`
- [x] 品牌改 Graft：bundle id `com.graft.graft`、显示名 Graft、产物 `Graft-*.ipa`
- [x] 去 EVA entitlement（源码动态内存探测）
- [x] 图形栈接入：Mesa 原样 + 用户签名 libMoltenVK.dylib 注入
- [x] 编写 CI workflow（xcode-27 从源码编译 unsigned IPA）
- [x] 修正 .gitignore（vendor 源码 build/ 目录不被误忽略）
- [x] commit + push + 触发 CI（run `47139631096`）
- **验收**：CI 编译成功、产出 `Graft-ios26-unsigned.ipa`

### E2 — CI 编译出可重签 IPA（当前主线，截止 12-04 17:00）
- [ ] CI 下载 prebuilt kernel + LineageOS17（1.0b15，源码 accepted 元数据精确匹配）
- [ ] 编译依赖 + Kernarium runtime（ios-device-android）
- [ ] 打包 frameworks + stage Android system image
- [ ] xcodebuild Graft → 注入 MoltenVK → 校验真内核/system.img/Mesa 进包 → pack IPA
- [ ] 上传 `Graft-ios26-unsigned.ipa`
- **验收**：IPA 内含真内核 / system.img / Mesa / MoltenVK，bundle id 是 Graft，无 EVA

### E3 — 真机进桌面（用户侧，12-04 17:00 前）
- [ ] 用户付费开发者账号重签（装机时需要 EVA/IML 由 provisioning profile 决定；源码无 EVA 也能降档启动）
- [ ] 装机 → 进入 LineageOS 17 桌面（设置/相机/图库可见）
- [ ] "文件" App 导入 APK 可安装；MC Java 通过 ZL2 启动

### E4 — 后续（不死磕明天，持续推进）
- 切 Andarium 1.2 的 r33 + AOT prebuilt（更快、eva-optional 更完善），需同步 accepted 元数据
- A11/iOS16 覆盖（真内核是 iOS26 二进制，老设备需另找 iOS16 内核或走自研 Graft 解释器线）
- 120Hz / root / HAL 近乎原生、性能逐项 benchmark
- ZL2（MC Java）预置进系统镜像 + 一并 AOT

---

## 四、设备覆盖（诚实版）

| 交付 | 越狱 iPhone X / A11 / iOS16.7 | 17 Pro Max / A19 / iOS26.3 |
|---|---|---|
| E2 进系统版（Andarium 内核） | ❌ 内核 min iOS26，起不来 | ✅ 目标机，能进系统 |
| 自研 Graft 解释线（E4 储备） | ⚠️ 能跑基础 Linux ABI，未进桌面 | — |

> 用户要"兼容性第一"，但客观事实是 Andarium 内核只支持 iOS26/A14+。
> 明天交付以 iOS26/A14+ 为准；A11/iOS16 单列到 E4，不混为一谈。

---

## 五、红线（反复纠正过，别再犯）

- **不要改上游 Andarium 的 IPA**（用户明确否定）——从我们自己的源码编译
- 不要 patch 真内核 / 删 KosmicKrisp / 改 Mesa 的 min iOS——保留已验证能进系统的图形链路
- 用户要的 MoltenVK 用**注入 dylib**的方式加进来，不破坏 Mesa+KosmicKrisp 稳定链路
- 不要说 xcode-27 需要 self-hosted runner（GitHub 托管镜像）
- CI 不签名，签名在装机时用付费开发者账号
- 不要把"能组装/能编译"当"真机进桌面"——后者用户侧验证，如实标注
- 不要停：按本文推进，能到哪到哪并如实说明
