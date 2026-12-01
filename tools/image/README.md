# Graft 安卓客体镜像管线

## 三条构建路径

| 路径 | 产物 | 用途 | 现状 |
|---|---|---|---|
| 占位镜像 | 16 KB `system.erofs` | 随 IPA 内置，打通「零下载 → 校验 → 只读挂载 → overlay」全链路 | ✅ `make_placeholder.py`，CI 默认 |
| 最小镜像 | 几十 KB 的 `system.erofs` | 带真实目录树的 erofs，验证 mount | ✅ 可用 `build-rootfs.sh` |
| 完整 AOSP 17 | 8–10 GB `system.erofs` | 真正运行 Android 17 桌面 / 任意 APK | 🚧 需 AOSP 源码 + 数小时构建 |

## 占位镜像（随 IPA 内置，零下载）

```bash
python3 tools/image/make_placeholder.py app/Graft/Resources/system.erofs
```

无外部依赖、确定性输出。生成 offset 1024 处 classic magic `0xE05F2447` 的
合法最小 EROFS，通过 `core::image::validate()` 与 `graft_validate_image_file()`
的全部校验。XcodeGen 把它作为 bundle 资源打进 IPA，`GuestBoot.boot()` 从
`Bundle.main` 读取——**安装完即可用，不需要额外下载镜像**。

> 物理限制：完整 Android 17 镜像 8–10 GB，苹果 IPA 与 GitHub Actions runner
> 都放不下。当前内置的是占位镜像（能过校验、能规划挂载，但不含真实系统）。
> 注入真镜像见下方「完整 AOSP 17 镜像」。

## 最小镜像（已可用）

```bash
# 需要 erofs-utils：apt install erofs-utils
mkdir -p rootfs/system/{bin,framework,lib64}
cp your-arm64-binary rootfs/system/bin/hello
echo 'ro.build.version.release=13' > rootfs/system/build.prop
bash tools/image/build-rootfs.sh rootfs system.erofs
```

生成的镜像放到 `app/Graft/Resources/system.erofs`（随 IPA 内置）后，
`GuestBoot.boot()` 从 `Bundle.main` 读取，经 `graft_validate_image_file()`
校验 EROFS 超级块，再规划 `system.erofs(ro) + overlay(/data)` 挂载。

> 超级块在文件偏移 1024。经典 erofs 在该处写 magic `0xE05F2447`；
> mkfs.erofs >= 1.7 写 v2 超级块（checksum + version=3）。两者都支持。

## 完整 AOSP 17 镜像（路线图 M5）

1. `repo init -u https://android.googlesource.com/platform/manifest -b android-17.0.0_rXX`
2. `lunch generic_arm64-ap1a-userdebug && m -j`
3. 取 `out/target/product/generic_arm64/system/` 作为 `build-rootfs.sh` 的输入，
   得到真实 `system.erofs`
4. 用 `tools/aotc` 扫描 `system/lib64/*.so` 生成 AOT manifest，
   把选中的库翻译结果编入 App 签名 `__TEXT`

### 注入真镜像（零代码改动）

把构建好的 `system.erofs` 覆盖到 `app/Graft/Resources/system.erofs` 后直接
构建即可；或在触发 CI 时把真镜像作为名为 `guest-image` 的 artifact 上传，
并填入 `image_artifact=guest-image`，CI 会下载并打进 IPA。两种方式都不改
任何 Swift/Rust 代码，`GuestBoot` 会从 `Bundle.main` 加载到真镜像。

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
