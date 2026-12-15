#!/system/bin/sh
MODDIR=$(CDPATH= cd "${0%/*}" 2>/dev/null && pwd -P) || exit 1
DATA=${FEATHER_DATA:-/data/adb/feather}
# 先停监督与守护进程（守护进程退出时会还原自己的全部修改）
sh "$MODDIR/service.sh" stop
# 兜底：守护进程若被强杀，按还原日志回放（只回放本次开机产生的记录）
[ -x "$MODDIR/bin/feather" ] && FEATHER_DATA="$DATA" FEATHER_MODDIR="$MODDIR" "$MODDIR/bin/feather" journal-restore >/dev/null 2>&1
# 卸载可能由模块加载的可逆充电辅助内核模块（cvchg.ko 卸载时原子还原所有钩子）
if grep -q '^cvchg ' /proc/modules 2>/dev/null; then
  rmmod cvchg 2>/dev/null || true
fi
rm -f "$DATA/state" "$DATA/.cvchg_ht_hold" "$DATA"/*.tmp* "$DATA"/.*.tmp* "$DATA/.restore.journal" "$DATA/control.sock" "$DATA/featherd-daemon.pid" 2>/dev/null
# 保留用户配置，便于重装后沿用
exit 0
