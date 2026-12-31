#!/system/bin/sh
# Blocking stage: prepare files and apply memory-only ephemeral props before SurfaceFlinger/Zygote start.
MODDIR=$(CDPATH= cd "${0%/*}" 2>/dev/null && pwd -P) || exit 0
DATA=${FEATHER_DATA:-/data/adb/feather}
mkdir -p "$DATA" 2>/dev/null || exit 0
for f in config.ini games.conf rules.conf corealloc.conf apps.conf labels.conf; do
  [ -e "$DATA/$f" ] || cp "$MODDIR/etc/$f" "$DATA/$f" 2>/dev/null
done
# A deliberate manual stop (or upgrade stop) lasts until the next boot or an explicit ctl.sh start.
rm -f "$DATA/stop" 2>/dev/null
[ -e "$MODDIR/disable" ] || [ -e "$MODDIR/remove" ] && exit 0
[ -x "$MODDIR/bin/feather" ] || exit 0
# 仅按用户配置以 resetprop -n 注入纯内存一次性属性（不改分区、不写 persist.*），
# 写入前先记入 .prop.journal（绑定 boot_id），停用/还原/卸载后零残留。
FEATHER_DATA="$DATA" FEATHER_MODDIR="$MODDIR" "$MODDIR/bin/feather" boot-props >/dev/null 2>&1 || true
exit 0
