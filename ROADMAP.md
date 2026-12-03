# Graft 路线图（2026-12-03 重定：走 Andarium 线，聚焦"能进系统"）

> 本版推翻此前所有版本。用户最新指令（原话）：
> 1. "opengl、opengl es 用 Andarium 用的，moltenvk 用这个里面的 dylib"
> 2. "不是让你直接用，是你要改一下"
> 3. "mc java 是用 ZL2 运行，你可以内置到安卓里，并且到时候，一并 Aot 了，M3 不太需要了吧，现在走 Andarium 那条线，效率和稳定性、兼容性第一！"
> 4. "里程碑也要重新设计，明天下午 5 点之前我要看到成果，（能成功进入系统的那一版）"
>
> **硬截止：2026-12-04 17:00（GMT+8）交付"能进系统"的那一版。**
> **诚实基线**：真机进桌面只能在你侧验证；沙箱能交付的是"组装完整、图形栈已改、镜像内置、可重签安装"的 IPA。

---

## 一、路线转向：从"纯自研 runtime"到"走 Andarium 线"

此前主线是自研 Graft runtime（用户态重建 Linux ABI）。用户最新决定**改为走 Andarium 那条线**，理由原话："效率和稳定性、兼容性第一"。

这意味着交付形态变了：

| 维度 | 旧路线（已弃） | 新路线（Andarium 线） |
|---|---|---|
| 内核 | 自研用户态 ABI（M2.8 解释器） | **Andarium 真内核**：KRuntime_Android_6_18_4K.framework（44M，Linux 6.18 UML 原生 arm64） |
| Java/ART | 自研 DEX/ART（旧 M3） | **砍掉**：MC Java 用 **ZL2（ZalithLauncher2）** 内置进安卓，一并 AOT |
| OpenGL/ES | 自研 Zink 逻辑 | **Andarium 的 MesaEGL + MesaGallium（Zink）**，已 patch |
| Vulkan | 上游 MoltenVK.framework | **用户上传 zip 里已签名的 libMoltenVK.dylib** |
| 系统镜像 | 占位 system.erofs | **Andarium 真实 LineageOS 17 镜像**（1.1GB system.img，GPT 分区） |
| AOT | 自研 aotc 清单 | **Andarium UmlArm64Aot.framework（366M）** 预编译 AOT |

**"我们的"（不冒充）如何体现**：不是把 Andarium IPA 改名重签。是拿 Andarium 验证过的内核/镜像/AOT 作地基，按用户要求**替换图形栈**（Mesa Zink + 用户签名 MoltenVK，去掉 KosmicKrisp），改成 Graft 的 bundle id / 签名体系（无 EVA），重新组装。图形层和交付物是 Graft 的，内核/镜像是 Andarium 线的技术选型。

---

## 二、图形栈改造（用户明确要求，已落地）

用户要求"用 Andarium 的，但要改一下"。从 Mach-O 读到的客观事实与改动：

| 二进制 | 原始 min iOS | 原始依赖 | 改动（tools/patch_graphics.py） |
|---|---|---|---|
| MesaEGL.framework/MesaEGL | 26.0 | MesaGallium | min iOS → **16.0** |
| MesaGallium.framework/MesaGallium | 26.0 | **KosmicKrisp** | min iOS → **16.0**；依赖 KosmicKrisp → **libMoltenVK.dylib** |
| KRuntime_Android_6_18_4K（真内核） | 26.0 | **KosmicKrisp** ← 关键！ | 依赖 KosmicKrisp → **libMoltenVK.dylib** |
| libMoltenVK.dylib（用户 zip） | 15.0 | Metal / UIKit 等 | 原样使用（已签名，v1.4.3） |

**关键发现**：真内核 KRuntime 自己也通过 `@rpath` 加载 KosmicKrisp 作为 Vulkan ICD——
只改 MesaGallium 不够，内核那一层才是真正决定用哪个 Vulkan 实现的地方。两者都已 patch。

改造后链路：`OpenGL 4.6 / GLES 3.2 → MesaEGL + MesaGallium(Zink) → libMoltenVK(用户签名) → Metal`。
**KosmicKrisp.framework 已从包中删除**（它需要 Metal4 覆盖不了老设备，且用户要求 MoltenVK-only）。
注：MesaGallium 二进制里 `VK_DRIVER_ID_MESA_KOSMICKRISP` 是枚举名字符串常量，不影响加载，无需也无法去除。

注意：真内核 KRuntime/UmlArm64Aot/主程序仍是 iOS26 二进制——"能进系统版"实际覆盖 iOS26/A14+；Mesa 库降到 16 是为了让图形库不在更老系统上成为额外阻碍，但内核才是设备门槛的决定因素。

---

## 三、里程碑重设（围绕"明天 17:00 进系统版"）

### E0 — 图形栈改造 ✅（已完成）
- [x] 从 Andarium.app 提取 MesaEGL / MesaGallium（Zink）
- [x] 从用户 zip 提取已签名 libMoltenVK.dylib
- [x] patch Mesa min iOS 26→16、MesaGallium 依赖 KosmicKrisp→libMoltenVK
- [x] Mach-O 解析器逐项验证（min iOS 16、无 KosmicKrisp 残留）
- **验收**：`patch_graphics.py --print` 三项断言通过 ✅

### E1 — 进系统版组装（当前主线，截止 12-04 17:00）
**目标**：产出一个**内置真实 Android 17 系统 + 真内核 + 改造后图形栈**、可重签安装的 Graft IPA。
- [ ] 以 Andarium 完整包为地基：真内核 KRuntime + UmlArm64Aot + 1.1GB system.img + init_boot
- [ ] 替换图形栈：植入 patch 后的 MesaEGL/MesaGallium + libMoltenVK.dylib，移除 KosmicKrisp
- [ ] Graft 品牌化：bundle id `com.graft.ios`、显示名 Graft、无 EVA entitlements
- [ ] 内置 ZL2（MC Java）：APK 预置进系统镜像或随包分发，AOT 一并处理
- [ ] 产 unsigned IPA（CI 不签名），装机时企业重签（tools/sign-enterprise.sh 逐个重签 embedded framework）
- [ ] CI 验证：IPA 内含真内核 / system.img / Mesa / MoltenVK / 无 KosmicKrisp
- **验收**：IPA 可安装、启动进入 Android 17 桌面、图形走 MoltenVK（真机侧验证）

### E2 — 真机进桌面验证（用户侧，12-04 17:00 前）
- [ ] 用户企业重签 + 装机
- [ ] 进入 LineageOS 17 桌面（设置/相机/图库可见）
- [ ] "文件" App 导入 APK 可安装
- [ ] MC Java 通过 ZL2 启动

### E3 — 后续（不死磕明天，持续推进）
- A11/iOS16 覆盖：Andarium 内核是 iOS26 二进制，老设备需另找 iOS16 内核或走自研 Graft 解释器线
- 120Hz / root / HAL 近乎原生
- 性能逐项 benchmark

---

## 四、设备覆盖（诚实版）

| 交付 | 越狱 iPhone X / A11 / iOS16.7 | 17 Pro Max / A19 / iOS26.3 |
|---|---|---|
| E1 进系统版（Andarium 内核） | ❌ 内核 min iOS26，起不来 | ✅ 目标机，能进系统 |
| 自研 Graft 解释线（E3 储备） | ⚠️ 能跑基础 Linux ABI，未进桌面 | — |

> 用户要"兼容性第一"，但客观事实是 Andarium 内核只支持 iOS26/A14+。
> 明天交付的"能进系统版"以 iOS26/A14+ 为准；A11/iOS16 的进系统路径单列到 E3，不混为一谈。

---

## 五、红线（反复纠正过，别再犯）

- 不要套上游 Andarium IPA 改名冒充"我们的"——图形栈必须按用户要求改造，bundle/签名是 Graft 的
- 不要把 KosmicKrisp 留在链路里——用户要 MoltenVK，且它覆盖不了老设备
- 不要说 xcode-27 需要 self-hosted runner（GitHub 托管镜像）
- CI 不签名，签名在装机时
- 不要把"能组装"当"真机进桌面"——后者用户侧验证，如实标注
- 不要停：按本文推进，能到哪到哪并如实说明
