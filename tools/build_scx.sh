#!/bin/bash
# ============================================================================
#  构建 FeatherTune v5.0 Linux 6.12 sched_ext BPF 调度器与静态 AArch64 加载器
#    bash tools/build_scx.sh
#  依赖：
#    - clang (NDK 27 或系统 clang >= 17) 编译 scx/scx_feather.bpf.c (-target bpf)
#    - /opt/aarch64-bpf/sysroot (静态 AArch64 libbpf.a + libelf.a + libz.a + libzstd.a)
#    - aarch64-linux-gnu-gcc 静态链接生成 module/bin/scx_feather
# ============================================================================
set -euo pipefail
cd "$(dirname "$0")/.."

SYS=/opt/aarch64-bpf/sysroot/usr
KBUILD=/mnt/d/Tools/kbuild
ACK="$KBUILD/ack_bpf/android_kernel_common_sm8850-main/tools"
BPF_OBJ="$KBUILD/scx_feather.bpf.o"
BPF_STRIP="$KBUILD/scx_feather.stripped.bpf.o"
EMBED_HDR="$KBUILD/scx_feather_bpf_embed.h"

# 1. 编译 CO-RE BPF 目标文件（优先使用系统 clang，缺失时自动调用 NDK 27 clang.exe；-mcpu=v3 启用原生 BPF 原子位操作）
if command -v clang >/dev/null 2>&1; then
  clang -O2 -g -target bpf -mcpu=v3 -D__TARGET_ARCH_arm64 \
    -I "$KBUILD" -I "$ACK/lib" -I "$PWD/scx" \
    -c scx/scx_feather.bpf.c -o "$BPF_OBJ"
  cp -f "$BPF_OBJ" "$BPF_STRIP"
  llvm-strip -g "$BPF_STRIP"
else
  NDK_WIN='D:\Tools\asdk\ndk\27.2.12479018\toolchains\llvm\prebuilt\windows-x86_64\bin'
  /mnt/d/Tools/asdk/ndk/27.2.12479018/toolchains/llvm/prebuilt/windows-x86_64/bin/clang.exe \
    -O2 -g -target bpf -mcpu=v3 -D__TARGET_ARCH_arm64 \
    -I 'D:\Tools\kbuild' -I 'D:\Tools\kbuild\ack_bpf\android_kernel_common_sm8850-main\tools\lib' \
    -I 'd:\Gemini\羽量调度\scx' \
    -c 'd:\Gemini\羽量调度\scx\scx_feather.bpf.c' -o 'D:\Tools\kbuild\scx_feather.bpf.o'
  cp -f "$BPF_OBJ" "$BPF_STRIP"
  /mnt/d/Tools/asdk/ndk/27.2.12479018/toolchains/llvm/prebuilt/windows-x86_64/bin/llvm-strip.exe \
    -g 'D:\Tools\kbuild\scx_feather.stripped.bpf.o'
fi

# 2. 生成嵌入式字节数组头文件
python3 - "$BPF_STRIP" "$EMBED_HDR" <<'PY'
import pathlib, sys
b = pathlib.Path(sys.argv[1]).read_bytes()
lines = [
    '/* Auto-generated from scx/scx_feather.bpf.c (CO-RE BPF ELF) */',
    '#ifndef __SCX_FEATHER_BPF_EMBED_H',
    '#define __SCX_FEATHER_BPF_EMBED_H',
    '#include <stddef.h>',
    'static const unsigned char scx_feather_bpf_o[] = {',
]
for i in range(0, len(b), 16):
    lines.append('  ' + ', '.join(f'0x{x:02x}' for x in b[i:i+16]) + ',')
lines += ['};', f'static const size_t scx_feather_bpf_o_len = {len(b)};', '#endif', '']
pathlib.Path(sys.argv[2]).write_text('\n'.join(lines), encoding='utf-8')
print(f'embedded scx_feather.bpf.o: {len(b)} bytes')
PY

# 3. 静态交叉编译 AArch64 加载器 -> module/bin/scx_feather
aarch64-linux-gnu-gcc -O2 -static -Wall -Wextra \
  -I "$PWD/scx" -I "$KBUILD" -I "$SYS/include" -I "$ACK/include/uapi" \
  scx/scx_loader.c \
  "$SYS/lib/aarch64-linux-gnu/libbpf.a" \
  "$SYS/lib/aarch64-linux-gnu/libelf.a" \
  "$SYS/lib/aarch64-linux-gnu/libz.a" \
  "$SYS/lib/aarch64-linux-gnu/libzstd.a" \
  -lpthread -o module/bin/scx_feather.tmp

aarch64-linux-gnu-strip -s module/bin/scx_feather.tmp
readelf -h module/bin/scx_feather.tmp | grep -q 'Machine:.*AArch64'
if readelf -l module/bin/scx_feather.tmp | grep -q INTERP; then
  echo 'error: module/bin/scx_feather must be statically linked' >&2
  rm -f module/bin/scx_feather.tmp
  exit 1
fi
mv -f module/bin/scx_feather.tmp module/bin/scx_feather
chmod 0755 module/bin/scx_feather
echo "built module/bin/scx_feather: $(stat -c %s module/bin/scx_feather) bytes"
qemu-aarch64-static module/bin/scx_feather --probe
