#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
KT="${KT:-/root/kbuild-6.12}"
LLVM_VER="${LLVM_VER:--19}"
SYMVERS="${SYMVERS:-$ROOT/kmod/op15_6.12.symvers}"
SRC="$ROOT/kmod/cvchg.c"
BUILD="${BUILD:-/tmp/feathertune_build_cvchg}"
OUT="$ROOT/module/bin/cvchg.ko"

[ -d "$KT" ] || { echo "ERROR: kernel tree not found at KT=$KT" >&2; exit 2; }
[ -f "$SRC" ] || { echo "ERROR: missing $SRC" >&2; exit 2; }
[ -f "$SYMVERS" ] || { echo "ERROR: missing $SYMVERS" >&2; exit 2; }

# 备份并在退出时无损恢复内核树原始 Module.symvers，避免污染其它外部模块构建
ORIG_SYMVERS_BAK=""
cleanup() {
  if [ -n "$ORIG_SYMVERS_BAK" ] && [ -f "$ORIG_SYMVERS_BAK" ]; then
    mv -f "$ORIG_SYMVERS_BAK" "$KT/Module.symvers"
  fi
}
trap cleanup EXIT
if [ -f "$KT/Module.symvers" ]; then
  ORIG_SYMVERS_BAK="$(mktemp /tmp/kbuild_symvers.XXXXXX)"
  cp -f "$KT/Module.symvers" "$ORIG_SYMVERS_BAK"
fi
cp -f "$SYMVERS" "$KT/Module.symvers"

rm -rf "$BUILD"
mkdir -p "$BUILD"
cp -f "$SRC" "$BUILD/cvchg.c"
printf 'obj-m := cvchg.o\n' > "$BUILD/Makefile"

echo "== Building cvchg.ko (ARCH=arm64 LLVM=$LLVM_VER KT=$KT) =="
make -C "$KT" ARCH=arm64 LLVM="$LLVM_VER" M="$BUILD" modules

KO="$BUILD/cvchg.ko"
[ -f "$KO" ] || { echo "ERROR: build did not produce $KO" >&2; exit 1; }

echo "== Stripping debug info =="
llvm-strip"$LLVM_VER" --strip-debug "$KO"

echo "== Verifying 6 offline ABI/CRC/kCFI/SCS gates =="
python3 "$ROOT/tools/verify_ko.py" "$KO" "$SYMVERS"

mkdir -p "$(dirname "$OUT")"
cp -f "$KO" "$OUT"
chmod 0644 "$OUT"
echo "== Installed verified kernel module -> $OUT ($(stat -c%s "$OUT") B) =="
sha256sum "$OUT"

if [ -f "$ROOT/module/bin/feather" ]; then
  PATH="/root/.cargo/bin:$PATH"
  if command -v rustc >/dev/null 2>&1; then
    python3 "$ROOT/tools/build_info.py"
  fi
fi
