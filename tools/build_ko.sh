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

# Sync exact device CRCs into kernel tree Module.symvers (avoid duplicate KBUILD_EXTRA_SYMBOLS load)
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

echo "== Verifying 5 offline ABI/CRC/kCFI gates =="
python3 "$ROOT/tools/verify_ko.py" "$KO" "$SYMVERS"

mkdir -p "$(dirname "$OUT")"
cp -f "$KO" "$OUT"
chmod 0644 "$OUT"
echo "== Installed verified kernel module -> $OUT ($(stat -c%s "$OUT") B) =="
sha256sum "$OUT"
