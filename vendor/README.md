# vendor/kernarium —— 参考源码（不参与产品构建）

> **2026-12-04 方向纠偏**：Graft 走自研运行时路线，不使用上游 Kernarium/Andarium 的内核、应用或 IPA。
> 本目录仅作为**参考源码**保留（其图形/内存/内核做法可查阅），**不在 Graft 的构建、CI 或产品里**。
> 下面的内容是上游构建管线的原始说明，保留以便查阅。

> `vendor/kernarium/` 是 Graft 的 **Android 17（LineageOS 24）系统镜像来源**。
> 2026-12-03 从 Kernarium 上游整套引入（775 文件），品牌已改为 Graft。

## 这是什么

`vendor/kernarium/android/lineage-24/` 是一个完整的 **LineageOS 24 / Android 17 UML guest producer**：
从 LineageOS 官方 pin 的源码（AOSP `android-17.0.0_r1`）构建出 Graft 用的
`system.img`（含 system/product/system_ext/vendor/odm 的 GPT 磁盘）、`init_boot`、recovery，
以及安装进 IPA 的紧凑 rootfs release。

- **530+ 文件**：构建脚本、128 个上游 patch 系列、device overlay、Mesa Venus 第三方源、verifier
- **kernel/**：mainline 6.18 内核构建输入（product=android）
- **scripts/patch_series.py**：patch 系列格式与校验工具

## 目录映射（保持上游相对路径，勿移动）

```
vendor/kernarium/                  ← 对应上游仓库根
├── android/lineage-24/            ← producer（build/ metadata/ overlay/ patches/ tools/ support/）
├── kernel/
│   ├── common/                    ← 内核公共配置/补丁
│   └── mainline-6.18/             ← 6.18 内核 Android 产品构建
└── scripts/patch_series.py        ← patch 工具
```

脚本用 `$ROOT_DIR = $SCRIPT_DIR/../../..` 解析，目录层级**不能改**。已验证：所有 build 脚本 `--help`、verifier、patch_series.py 在 Graft 新位置均可独立运行。

## 构建四步（x86_64 Linux 构建机，非沙箱）

```sh
V=vendor/kernarium/android/lineage-24

# 1. 准备源码（唯一联网步骤：repo init/sync LineageOS 24 + Mesa Venus）
bash "$V/build/prepare-sources.sh" --aosp-source /abs/path/to/aosp --jobs N

# 2. 应用上游 patch 系列（离线）
bash "$V/build/apply-aosp-patches.sh" --aosp-source /abs/path/to/aosp

# 3. 编译（lunch lineage_andarium-cp2a-user + m target-files-package，数小时）
bash "$V/build/build-aosp.sh" --aosp-source /abs/path/to/aosp \
     --out /abs/path/to/out --kernel-artifact /abs/path/to/kernel-art --jobs N

# 4. 组装 system.img（GPT）+ 发布 release
bash "$V/build/assemble-image.sh" --target-files <target_files.zip> \
     --kernel-artifact <dir> --mkbootfs <path> --mkbootimg <path> --output <dir>
```

每步 `--help` 是权威接口。产物 `system.img` 交给上层组装进 IPA。

## 品牌与上游的关系

| 项 | 值 | 说明 |
|---|---|---|
| 产品技术 codename | `lineage_andarium` | **保留**：128 patch / verifier / manifest 靠它做 tree-hash 校验 |
| PRODUCT_BRAND / MANUFACTURER / MODEL | `Graft` | 已改：系统"设置→关于"显示 Graft |
| ro.soc.manufacturer | `Graft` | 已改 |
| 源码来源 | LineageOS 官方 `lineage-24.0`（pin 固定 commit） | 不 fork 整个 AOSP，只 pin + patch |

## 诚实边界

- 完整构建需要 **x86_64 Linux 构建机 + 64GB+ RAM + 数百 GB 磁盘 + 数小时**（1239 个 repo 项目）。
  CI/沙箱无法完成全量编译；交付的是**可复现的构建管线**。
- "明天 17:00 能进系统"的真机验证在用户侧；Graft 侧交付这套管线 + 可重签 IPA。
- 本目录保留上游原版权/LICENSE（GPL-2.0 / Apache-2.0），是对上游构建的引用与改造，非抄袭冒充。
