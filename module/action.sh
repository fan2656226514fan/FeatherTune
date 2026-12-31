#!/system/bin/sh
# 确保羽量调校守护进程运行并输出简洁状态摘要（无网络监听端口；WebUI 请从管理器打开）
MODDIR=$(CDPATH= cd "${0%/*}" 2>/dev/null && pwd -P) || exit 1
DATA=${FEATHER_DATA:-/data/adb/feather}
BIN="$MODDIR/bin/feather"
[ -x "$BIN" ] || { echo '! Rust daemon is missing'; exit 1; }
if [ -e "$MODDIR/disable" ] || [ -e "$MODDIR/remove" ]; then
  echo '! FeatherTune module is disabled; enable it in manager first'
  exit 1
fi
if [ -e "$DATA/stop" ]; then
  rm -f "$DATA/stop" 2>/dev/null
fi
sh "$MODDIR/service.sh" ensure >/dev/null 2>&1 || exit 1
i=0
ready=0
while [ "$i" -lt 25 ]; do
  if [ -S "$DATA/control.sock" ]; then
    if FEATHER_DATA="$DATA" FEATHER_MODDIR="$MODDIR" "$BIN" status 2>/dev/null | grep -qx 'runner=running'; then
      ready=1
      break
    fi
  fi
  sleep 0.2 2>/dev/null || sleep 1
  i=$((i + 1))
done
[ "$ready" = "1" ] || { echo '! FeatherTune daemon not ready; check /data/adb/feather/feather.md or run ctl.sh start'; exit 1; }
st=$(FEATHER_DATA="$DATA" FEATHER_MODDIR="$MODDIR" "$BIN" status 2>/dev/null)
prof=$(printf '%s\n' "$st" | sed -n 's/^profile=//p' | head -1)
scx=$(printf '%s\n' "$st" | sed -n 's/^scx_engine=//p' | head -1)
gov0=$(printf '%s\n' "$st" | sed -n 's/^gov_perf=//p' | head -1)
gov6=$(printf '%s\n' "$st" | sed -n 's/^gov_prime=//p' | head -1)
echo "FeatherTune running | profile=${prof:-?} | engine=${scx:-?} | gov=${gov0:-?}/${gov6:-?}"
echo "Control: UNIX Socket (0600, no TCP port) · Log: $DATA/feather.md"
echo "Open WebUI in KernelSU / SukiSU / APatch Manager, or use: sh $MODDIR/bin/ctl.sh status"
