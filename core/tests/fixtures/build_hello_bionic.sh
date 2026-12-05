#!/bin/sh
# Build the bionic startup probe with the Android NDK. Static linking keeps the
# ELF self-contained so the interpreter can run it without a dynamic loader.
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
NDK_ROOT=${NDK_ROOT:-/tmp/ndk/android-ndk-r27c}
CC="$NDK_ROOT/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android30-clang"
"$CC" -static -O1 -fno-omit-frame-pointer -o "$HERE/hello_bionic.elf" "$HERE/hello_bionic.c"
echo "built $HERE/hello_bionic.elf"
