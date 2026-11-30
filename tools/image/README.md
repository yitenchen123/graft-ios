# Graft 安卓客体镜像管线

## 两条构建路径

| 路径 | 产物 | 用途 | 现状 |
|---|---|---|---|
| 最小镜像 | 几十 KB 的 `system.erofs` | 打通「校验 → 只读挂载 → overlay」启动链路 | ✅ 可用 `build-rootfs.sh` |
| 完整 AOSP | 数百 MB ~ 1 GB 的 `system.erofs` | 真正运行 Android 桌面 / APK | 🚧 需 AOSP 源码 + 数小时构建 |

## 最小镜像（已可用）

```bash
# 需要 erofs-utils：apt install erofs-utils
mkdir -p rootfs/system/{bin,framework,lib64}
cp your-arm64-binary rootfs/system/bin/hello
echo 'ro.build.version.release=13' > rootfs/system/build.prop
bash tools/image/build-rootfs.sh rootfs system.erofs
```

生成的镜像放到 App 的 Documents 目录后，`GuestBoot.boot()` 会通过
`graft_validate_image_file()` 校验 EROFS 超级块，再规划
`system.erofs(ro) + overlay(/data)` 挂载。

> 超级块在文件偏移 1024。经典 erofs 在该处写 magic `0xE05F2447`；
> mkfs.erofs >= 1.7 写 v2 超级块（checksum + version=3）。两者都支持。

## 完整 AOSP 镜像（路线图 M5）

1. `repo init -u https://android.googlesource.com/platform/manifest -b android-13.0.0_rXX`
2. `lunch generic_arm64-ap1a-userdebug && m -j`
3. 取 `out/target/product/generic_arm64/system/` 作为 `build-rootfs.sh` 的输入
4. 用 `tools/aotc` 扫描 `system/lib64/*.so` 生成 AOT manifest，
   把选中的库翻译结果编入 App 签名 `__TEXT`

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
