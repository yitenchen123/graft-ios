#!/bin/sh
# Build hello_bionic.elf: a real statically linked Android/bionic executable.
#
# Requires an unpacked Android NDK (the sysroot, the compiler-rt/unwind archives
# and the NDK's own lld are used; the NDK's clang is not):
#   NDK_ROOT=/path/to/android-ndk-r27c
#
# The NDK ships real static bionic (libc.a / libm.a) together with
# crtbegin_static.o / crtend_android.o, so the result is genuine Android libc
# code rather than a freestanding stub. The NDK's lld is used because the host
# lld cannot read bionic's zstd-compressed debug sections.
set -e
cd "$(dirname "$0")"

NDK_ROOT="${NDK_ROOT:?set NDK_ROOT to an unpacked Android NDK}"
API="${ANDROID_API:-35}"
TOOLCHAIN="$NDK_ROOT/toolchains/llvm/prebuilt/linux-x86_64"
SYSROOT="$TOOLCHAIN/sysroot"
LIBDIR="$SYSROOT/usr/lib/aarch64-linux-android/$API"
STATICDIR="$SYSROOT/usr/lib/aarch64-linux-android"
RUNTIME="$TOOLCHAIN/lib/clang/18/lib/linux"

PATH="$TOOLCHAIN/bin:$PATH"
export PATH

# -nostdlib: the host clang has no Android compiler-rt resource directory, so
# the NDK's builtins archive is passed explicitly. libdl.a is left out because
# it ships LLVM bitcode and the fixture does not use dlopen.
clang --target=aarch64-linux-android"$API" --sysroot="$SYSROOT" \
    -O2 -fno-strict-aliasing -static -fuse-ld="$TOOLCHAIN/bin/ld.lld" -nostdlib \
    "$LIBDIR/crtbegin_static.o" \
    hello_bionic.c \
    "$STATICDIR/libc.a" "$STATICDIR/libm.a" \
    "$RUNTIME/libclang_rt.builtins-aarch64-android.a" \
    "$RUNTIME/aarch64/libunwind.a" \
    "$LIBDIR/crtend_android.o" \
    -o hello_bionic.elf

llvm-readelf -h hello_bionic.elf | head -12
ls -l hello_bionic.elf
