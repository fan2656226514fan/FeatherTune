#!/system/bin/sh
MODDIR=$(CDPATH= cd "${0%/*}" 2>/dev/null && pwd -P) || exit 1
DATA=${FEATHER_DATA:-/data/adb/feather}
# 1. 先停监督与守护进程（守护进程正常退出时会还原全部硬件与线程 uclamp）
if ! sh "$MODDIR/service.sh" stop; then
  # 兜底强停残留 PID，确保后续 journal-restore 与目录清理不受并发干扰
  for pf in "$DATA/featherd-daemon.pid" "$DATA/supervisor.pid"; do
    p=$(cat "$pf" 2>/dev/null)
    case "$p" in ''|*[!0-9]*|0|1) continue ;; esac
    kill -9 "$p" 2>/dev/null || true
  done
  sleep 1
fi
# 2. 兜底：若守护进程曾被强杀，按持久化日志回放（.restore.journal + .adpf.journal + .prop.journal）
[ -x "$MODDIR/bin/feather" ] && FEATHER_DATA="$DATA" FEATHER_MODDIR="$MODDIR" "$MODDIR/bin/feather" journal-restore >/dev/null 2>&1
# 3. 卸载可能由模块加载的可逆充电辅助内核模块（cvchg.ko 卸载时原子还原所有钩子）
if grep -q '^cvchg ' /proc/modules 2>/dev/null; then
  rmmod cvchg 2>/dev/null || true
fi
# 4. 彻底清理用户配置与运行数据目录（严格白名单前缀护栏，拒绝路径穿越与父目录误删）
case "$DATA" in
  ""|"/"|"/data"|"/data/"|"/data/adb"|"/data/adb/"|*..* ) ;;
  "/data/adb/feather"|"/data/adb/feather/"*|"/tmp/"*|"/data/local/tmp/"*)
    rm -rf "$DATA" 2>/dev/null || true
    ;;
esac
exit 0
