#!/usr/bin/env bash
# 校验 E1 图形栈二进制已就位（不再联网下载）。
#
# 12-03 用户决定：OpenGL/ES 用 Andarium 的 Mesa，Vulkan 用用户上传 zip 里的
# 已签名 libMoltenVK.dylib。这些二进制已经 patch 并固化在 app/Graft/Frameworks/，
# 由 tools/patch_graphics.py 完成 min iOS 26->16 与 KosmicKrisp->MoltenVK 改写。
# CI 无需（也不应）再从上游拉取未 patch 的版本覆盖它们。
#
# 用法：./tools/fetch-moltenvk.sh   （无参数；幂等，仅校验）
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FW="$ROOT/app/Graft/Frameworks"
PY="$ROOT/tools/patch_graphics.py"

echo "[graphics] 校验 E1 图形栈二进制"
for f in "$FW/MesaEGL.framework/MesaEGL" \
         "$FW/MesaGallium.framework/MesaGallium" \
         "$FW/KRuntime_Android_6_18_4K.framework/KRuntime_Android_6_18_4K" \
         "$FW/libMoltenVK.dylib" \
         "$FW/MoltenVK.framework/MoltenVK"; do
  [ -f "$f" ] || { echo "[graphics] 缺失：$f" >&2; exit 1; }
  file "$f" | grep -q 'Mach-O.*arm64' || { echo "[graphics] 非 arm64 Mach-O：$f" >&2; exit 1; }
  echo "[graphics] OK $(basename "$f")"
done

python3 "$PY" --print "$FW/MesaEGL.framework/MesaEGL" | grep -q 'min iOS : 16.0.0' || {
  echo "[graphics] MesaEGL 未 patch 到 min iOS 16" >&2; exit 1; }
python3 "$PY" --print "$FW/MesaGallium.framework/MesaGallium" | grep -q 'min iOS : 16.0.0' || {
  echo "[graphics] MesaGallium 未 patch 到 min iOS 16" >&2; exit 1; }
python3 "$PY" --print "$FW/MesaGallium.framework/MesaGallium" | grep -q '@rpath/libMoltenVK.dylib' || {
  echo "[graphics] MesaGallium 依赖未切到 libMoltenVK" >&2; exit 1; }
! python3 "$PY" --print "$FW/MesaGallium.framework/MesaGallium" | grep -q 'KosmicKrisp' || {
  echo "[graphics] MesaGallium 仍残留 KosmicKrisp 依赖" >&2; exit 1; }
python3 "$PY" --print "$FW/KRuntime_Android_6_18_4K.framework/KRuntime_Android_6_18_4K" \
  | grep -q '@rpath/libMoltenVK.dylib' || {
  echo "[graphics] 真内核 KRuntime 未切到 libMoltenVK" >&2; exit 1; }
! python3 "$PY" --print "$FW/KRuntime_Android_6_18_4K.framework/KRuntime_Android_6_18_4K" \
  | grep -q 'KosmicKrisp' || {
  echo "[graphics] 真内核 KRuntime 仍残留 KosmicKrisp 依赖" >&2; exit 1; }

echo "[graphics] 全部通过：Mesa min iOS16 + 真内核/MesaGallium 均走 MoltenVK + 无 KosmicKrisp"
