#!/system/bin/sh
MODDIR=$(CDPATH= cd "${0%/*}" 2>/dev/null && pwd -P) || exit 1
DATA=${FEATHER_DATA:-/data/adb/feather}
# 1. 先停监督与守护进程（守护进程正常退出时会还原全部硬件与线程 uclamp）
sh "$MODDIR/service.sh" stop
# 2. 兜底：若守护进程曾被强杀，按持久化日志回放（.restore.journal + .adpf.journal + .prop.journal）
[ -x "$MODDIR/bin/feather" ] && FEATHER_DATA="$DATA" FEATHER_MODDIR="$MODDIR" "$MODDIR/bin/feather" journal-restore >/dev/null 2>&1
# 3. 卸载可能由模块加载的可逆充电辅助内核模块（cvchg.ko 卸载时原子还原所有钩子）
if grep -q '^cvchg ' /proc/modules 2>/dev/null; then
  rmmod cvchg 2>/dev/null || true
fi
# 4. 彻底清理用户配置与运行数据目录（带防误删护栏），避免重装后读取旧配置
case "$DATA" in
  ""|"/"|"/data"|"/data/"|"/data/adb"|"/data/adb/") ;;
  *) rm -rf "$DATA" 2>/dev/null || true ;;
esac
exit 0
