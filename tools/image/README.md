# Graft 安卓客体镜像管线

## 三条构建路径

| 路径 | 产物 | 用途 | 现状 |
|---|---|---|---|
| 占位镜像 | 16 KB `system.erofs` | 随 IPA 内置，打通「零下载 → 校验 → 只读挂载 → overlay」全链路 | ✅ `make_placeholder.py`，CI 默认 |
| 最小镜像 | 几十 KB 的 `system.erofs` | 带真实目录树的 erofs，验证 mount | ✅ 可用 `build-rootfs.sh` |
| 自建 LineageOS 24（Android 17） | ~1.1 GB `system.erofs` | 目标镜像：完整 Android 17 用户态 | 🚧 需 LineageOS 源码 + x86_64 构建机 + 数小时 |

Graft 只定义镜像契约（`core/src/image.rs` 的 EROFS 校验 + 挂载计划），
**不依赖任何第三方镜像仓库**。真镜像由本仓库的管线产出，或由使用者自行提供。

## 占位镜像（随 IPA 内置，零下载）

```bash
python3 tools/image/make_placeholder.py app/Graft/Resources/system.erofs
```

无外部依赖、确定性输出。生成 offset 1024 处真实 EROFS magic `0xE0F5E1E2` 的
合法最小 EROFS，通过 `core::image::validate()` 与 `graft_validate_image_file()`
的全部校验。XcodeGen 把它作为 bundle 资源打进 IPA，启动管线从 `Bundle.main`
读取——**安装完即可用，不需要额外下载镜像**。

> 尺寸说明：真实 Android 17 镜像约 1.1 GB，GitHub Actions artifact 单文件上传较慢
> 但对侧载 IPA 无硬限制（GB 级内置镜像的 IPA 已有同类项目验证可行）。
> 占位镜像只在 CI 未提供真镜像时兜底，保证构建链通。注入真镜像见下方「自建镜像」。

## 最小镜像（已可用）

```bash
# 需要 erofs-utils：apt install erofs-utils
mkdir -p rootfs/system/{bin,framework,lib64}
cp your-arm64-binary rootfs/system/bin/hello
echo 'ro.build.version.release=13' > rootfs/system/build.prop
bash tools/image/build-rootfs.sh rootfs system.erofs
```

生成的镜像放到 `app/Graft/Resources/system.erofs`（随 IPA 内置）后，
启动管线从 `Bundle.main` 读取：`graft_validate_image_file()` 校验超级块，
`core::image::Erofs` 解析 inode / 目录 / 文件并读出 `/system/bin/init`（或
`hello`），`graft_boot_guest()` 用 ELF loader 装载后在解释器上真实执行。

> 超级块在文件偏移 1024，magic 恒为 `0xE0F5E1E2`（v2 超级块同样如此）。
> 支持 `FLAT_PLAIN` / `FLAT_INLINE` 数据布局；压缩（1）与分块（4）布局会
> 明确报 `UnsupportedLayout`，不会误读。

## 自建 LineageOS 24（Android 17）镜像 —— 目标镜像

Graft 的目标系统是 **LineageOS 24（Android 17）**。构建需要 x86_64 Linux 构建机、
64 GB+ 内存、数百 GB 磁盘与数小时编译；CI 与沙箱无法完成全量编译。

### 1. 准备 LineageOS 24 源码

```bash
repo init -u https://github.com/LineageOS/android.git -b lineage-24.0 --depth=1
repo sync -c -j$(nproc) --no-clone-bundle
```

### 2. 构建 userdebug 镜像

```bash
source build/envsetup.sh
lunch lineage_<device>-userdebug      # 或通用 arm64 目标
m -j$(nproc) target-files-package
```

### 3. 转成 Graft 的 `system.erofs`

```bash
# 取 system 分区目录树作为 build-rootfs.sh 的输入
bash tools/image/build-rootfs.sh \
  out/target/product/<device>/system \
  app/Graft/Resources/system.erofs
```

### 4. 生成 AOT manifest

用 `tools/aotc` 扫描 `system/lib64/*.so` 生成 AOT manifest，
把选中的库翻译结果编入 App 签名 `__TEXT`（AOT 为地基，无 JIT 授权也能跑）。

### 注入真镜像（零代码改动）

三种方式，都不改任何 Swift/Rust 代码，`GuestBoot` 会从 `Bundle.main` 加载：

| 方式 | 做法 |
|---|---|
| 本地 | 覆盖 `app/Graft/Resources/system.erofs` 后直接构建 |
| CI artifact | 上传名为 `guest-image` 的 artifact，触发时填 `image_artifact=guest-image` |
| CI 直链 | 把 tar.gz 放到可访问的 URL，触发时填 `image_url=<url>` |

`BootCoordinator` 会区分占位与真镜像：占位镜像会在 UI 上明确标注
「未包含 Android 17 用户态」，不会把「镜像校验通过」当成「进桌面」。

## AOT / JIT 与镜像的关系

- **AOT（无 JIT 设备，如 stock iOS 26.3）**：AOT manifest 里的库在构建期翻译，
  编入已签名 `__TEXT`。客体 ELF 由解释器执行，热点走 AOT 原生代码。
- **JIT（越狱 iPhone X / 带 get-task-allow 的设备）**：`graft_capabilities()` 返回
  bit1，`xmem` 双视图内存在运行时编译热点块；AOT 仍作为基线。
- **解释器兜底**：任何未被 AOT/JIT 覆盖的代码由 AArch64 解释器执行，保证功能完整。
  M1/M2 已验证：`hello.elf`、`syscalls.elf` 全部经解释器跑通。

能力位由 `graft_capabilities(engine)` 返回：

| bit | 含义 |
|---|---|
| 0 | AOT 可用 |
| 1 | JIT 可用 |
| 2 | 解释器兜底可用 |
