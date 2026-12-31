#!/system/bin/sh
# FeatherTune 生命周期唯一入口（开机 / CLI / WebUI）。硬件还原由 Rust 守护进程负责。
MODDIR=$(CDPATH= cd "${0%/*}" 2>/dev/null && pwd -P) || exit 1
DATA=${FEATHER_DATA:-/data/adb/feather}
BIN="$MODDIR/bin"
STOP="$DATA/stop"
SUPPID="$DATA/supervisor.pid"
export FEATHER_DATA="$DATA" FEATHER_MODDIR="$MODDIR" FEATHER_WEBROOT="$MODDIR/webroot"
mkdir -p "$DATA" 2>/dev/null || exit 1

log() {
  md="$DATA/feather.md"
  if [ ! -s "$md" ]; then
    printf '# 羽量调校 · FeatherTune 运行日志\n\n> 路径：`/data/adb/feather/feather.md` · 标准 Markdown 表格日志，支持任意 Markdown 查看器、MT 管理器或 WebUI 直接可视化阅读。\n\n| 时间 | 级别 | 模块 | 事件详情 |\n| :--- | :---: | :--- | :--- |\n' >> "$md" 2>/dev/null
  fi
  msg=$(printf '%s' "$*" | tr '\r\n|' '  /')
  printf '| `%s` | 🛡️ `SUP` | `supervisor` | %s |\n' "$(date '+%m-%d %H:%M:%S')" "$msg" >> "$md" 2>/dev/null
}
read_pid() {
  p=$(cat "$1" 2>/dev/null)
  case "$p" in ''|*[!0-9]*|0|1) return 1 ;; esac
  printf '%s' "$p"
}
pid_is() {
  case "$1" in ''|*[!0-9]*|0|1) return 1 ;; esac
  if [ -x "$BIN/feather" ]; then
    # 使用内建 Rust _pid-is 替代 `tr '\000' ' ' < /proc/$1/cmdline`，
    # 彻底规避 Android toybox tr 在进程刚退出（read 返回 ESRCH）时 100% CPU 死循环的缺陷
    "$BIN/feather" _pid-is "$1" "$2" "$MODDIR"
    return $?
  fi
  kill -0 "$1" 2>/dev/null || return 1
  if [ "$2" = "daemon" ]; then
    exe=$(readlink "/proc/$1/exe" 2>/dev/null)
    case "$exe" in
      "$BIN/feather"|"$BIN/feather (deleted)"|*/feather_tune/bin/feather|*/feather_tune/bin/feather" (deleted)") return 0 ;;
    esac
  elif [ "$2" = "supervisor" ]; then
    grep -a -q -- '--supervise' "/proc/$1/cmdline" 2>/dev/null && return 0
  fi
  return 1
}
should_stop() {
  [ -e "$STOP" ] || [ -e "$MODDIR/disable" ] || [ -e "$MODDIR/remove" ] || [ ! -x "$BIN/feather" ]
}
wait_dead() {
  n=0
  while pid_is "$1" "$2"; do
    [ "$n" -ge 10 ] && return 1
    sleep 1
    n=$((n + 1))
  done
  return 0
}
wait_lock_free() {
  [ -x "$BIN/feather" ] || return 0
  lockf="$1"
  [ -e "$lockf" ] || return 0
  w=0
  while [ "$w" -lt 30 ]; do
    "$BIN/feather" _lock -n "$lockf" true >/dev/null 2>&1
    rc=$?
    [ "$rc" != "75" ] && return 0
    sleep 0.1 2>/dev/null || { sleep 1; w=$((w + 9)); }
    w=$((w + 1))
  done
  return 1
}
stop_all() {
  boot_id=$(cat "${FEATHER_PROC_ROOT:-/proc}/sys/kernel/random/boot_id" 2>/dev/null)
  printf '%s\n' "${boot_id:-stopped}" > "$STOP" || return 1
  sup=$(read_pid "$SUPPID")
  pid_is "$sup" supervisor && kill "$sup" 2>/dev/null
  daemon=$(read_pid "$DATA/featherd-daemon.pid")
  pid_is "$daemon" daemon && kill "$daemon" 2>/dev/null
  if ! wait_dead "$daemon" daemon; then
    log "daemon did not exit after SIGTERM; forcing stop"
    pid_is "$daemon" daemon && kill -9 "$daemon" 2>/dev/null
    # SIGKILL 跳过了守护进程自己的还原：用还原日志补上
    "$BIN/feather" journal-restore >/dev/null 2>&1
  fi
  if ! wait_dead "$sup" supervisor; then
    pid_is "$sup" supervisor && kill -9 "$sup" 2>/dev/null
  fi
  if pid_is "$daemon" daemon || pid_is "$sup" supervisor; then
    log "stop failed: process still alive"
    return 1
  fi
  # 等待外层 feather _lock 彻底释放 .supervisor.lock / .daemon.lock，避免 restart 竞态拿到 EWOULDBLOCK(75) 静默退出
  wait_lock_free "$DATA/.supervisor.lock" || log "warning: .supervisor.lock still busy after stop"
  wait_lock_free "$DATA/.daemon.lock" || log "warning: .daemon.lock still busy after stop"
  rm -f "$SUPPID" "$DATA/featherd-daemon.pid" "$DATA/control.sock"
  return 0
}
# 开机加速期间厂商会临时抬高频率地板/上限，等系统启动完成再接管（最多 180 秒）
wait_boot() {
  command -v getprop >/dev/null 2>&1 || return 0
  i=0
  while [ "$(getprop sys.boot_completed 2>/dev/null)" != "1" ] && [ "$i" -lt 90 ]; do
    should_stop && return 1
    sleep 2
    i=$((i + 1))
  done
  return 0
}
supervise() {
  if [ "${_FEATHER_SUP_LOCKED:-}" != "1" ]; then
    [ -x "$BIN/feather" ] || { log "missing feather binary for supervision lock"; return 1; }
    # 使用内建 Rust _lock 替代 shell flock，彻底规避 Android mksh FD_CLOEXEC 与 toybox/busybox 语法差异
    shell=$(readlink "/proc/$$/exe" 2>/dev/null)
    case "$shell" in
      */busybox) _FEATHER_SUP_LOCKED=1 "$BIN/feather" _lock -n "$DATA/.supervisor.lock" "$shell" sh "$MODDIR/service.sh" --supervise ;;
      *) _FEATHER_SUP_LOCKED=1 "$BIN/feather" _lock -n "$DATA/.supervisor.lock" sh "$MODDIR/service.sh" --supervise ;;
    esac
    rc=$?
    [ "$rc" = "75" ] && return 0
    return "$rc"
  fi
  should_stop && return 0
  echo $$ > "$SUPPID" || return 1
  child=
  cleanup() {
    trap '' TERM INT HUP
    if pid_is "$child" daemon; then
      kill "$child" 2>/dev/null
      if ! wait_dead "$child" daemon; then
        pid_is "$child" daemon && kill -9 "$child" 2>/dev/null
        "$BIN/feather" journal-restore >/dev/null 2>&1
      fi
    fi
    [ -n "$child" ] && wait "$child" 2>/dev/null
    [ "$(cat "$SUPPID" 2>/dev/null)" = "$$" ] && rm -f "$SUPPID"
  }
  trap '' HUP
  trap 'exit 0' TERM INT
  trap cleanup EXIT
  wait_boot || return 0
  tries=0
  while [ "$tries" -lt 30 ]; do
    should_stop && return 0
    for policy in "${FEATHER_SYS_ROOT:-/sys}/devices/system/cpu/cpufreq"/policy*; do
      [ -d "$policy" ] && break 2
    done
    sleep 1
    tries=$((tries + 1))
  done
  delay=2
  while ! should_stop; do
    start_ts=$(date +%s 2>/dev/null || echo 0)
    "$BIN/feather" run >/dev/null 2>&1 &
    child=$!
    wait "$child"
    rc=$?
    child=
    if [ "$rc" != "3" ]; then
      # 崩溃或被强杀后立即回放还原日志，避免退避等待或外部停止期间留着限频
      "$BIN/feather" journal-restore >/dev/null 2>&1
    fi
    should_stop && break
    if [ "$rc" = "3" ]; then
      log "another daemon owns the lock; not supervising a second one"
      break
    fi
    end_ts=$(date +%s 2>/dev/null || echo 0)
    if [ "$start_ts" -gt 0 ] 2>/dev/null && [ $((end_ts - start_ts)) -ge 60 ]; then
      delay=2
    fi
    log "daemon exited rc=$rc; retry in ${delay}s"
    remaining=$delay
    while [ "$remaining" -gt 0 ] && ! should_stop; do
      sleep 1
      remaining=$((remaining - 1))
    done
    [ "$delay" -lt 60 ] && delay=$((delay * 2))
    [ "$delay" -gt 60 ] && delay=60
  done
}
enable_in_config() {
  # 用户显式执行 start/restart 时，若此前因「还原频率与参数」写入了 enable=0，自动恢复 enable=1
  if [ -x "$BIN/feather" ] && [ -f "$DATA/config.ini" ]; then
    if grep -Eq '^[[:space:]]*enable[[:space:]]*=[[:space:]]*0([[:space:]]|#|$)' "$DATA/config.ini"; then
      FEATHER_DATA="$DATA" FEATHER_MODDIR="$MODDIR" "$BIN/feather" set enable 1 >/dev/null 2>&1 || true
    fi
  fi
}
clear_stale_boot_stop() {
  [ -e "$STOP" ] || return 0
  [ -e "$MODDIR/disable" ] || [ -e "$MODDIR/remove" ] && return 0
  cur_boot=$(cat "${FEATHER_PROC_ROOT:-/proc}/sys/kernel/random/boot_id" 2>/dev/null)
  prev_boot=$(cat "$STOP" 2>/dev/null)
  if [ -n "$cur_boot" ] && [ "$prev_boot" != "$cur_boot" ]; then
    rm -f "$STOP" 2>/dev/null
  fi
}
start_supervisor() {
  should_stop && return 0
  shell=$(readlink "/proc/$$/exe" 2>/dev/null)
  case "$shell" in
    */busybox) set -- "$shell" sh "$MODDIR/service.sh" --supervise ;;
    *) set -- sh "$MODDIR/service.sh" --supervise ;;
  esac
  if [ -x "$BIN/feather" ]; then
    _FEATHER_CTRL_LOCKED= _FEATHER_SUP_LOCKED= "$BIN/feather" _detach "$@"
  elif command -v setsid >/dev/null 2>&1; then
    _FEATHER_CTRL_LOCKED= _FEATHER_SUP_LOCKED= setsid "$@" </dev/null >/dev/null 2>&1 &
  else
    _FEATHER_CTRL_LOCKED= _FEATHER_SUP_LOCKED= "$@" </dev/null >/dev/null 2>&1 &
  fi
}
case "${1:-boot}" in
  start|stop|restart)
    if [ "${_FEATHER_CTRL_LOCKED:-}" != "1" ]; then
      if [ -x "$BIN/feather" ]; then
        export _FEATHER_CTRL_LOCKED=1
        shell=$(readlink "/proc/$$/exe" 2>/dev/null)
        case "$shell" in
          */busybox) exec "$BIN/feather" _lock "$DATA/.control.lock" "$shell" sh "$MODDIR/service.sh" "$@" ;;
          *) exec "$BIN/feather" _lock "$DATA/.control.lock" sh "$MODDIR/service.sh" "$@" ;;
        esac
      fi
    fi
    ;;
esac
check_not_disabled() {
  if [ -e "$MODDIR/disable" ] || [ -e "$MODDIR/remove" ]; then
    echo "! module is disabled or pending removal ($MODDIR); enable in manager first" >&2
    return 1
  fi
  return 0
}
case "${1:-boot}" in
  stop) stop_all ;;
  restart) check_not_disabled && stop_all && enable_in_config && rm -f "$STOP" && start_supervisor ;;
  start) check_not_disabled && enable_in_config && rm -f "$STOP" && start_supervisor ;;
  boot) clear_stale_boot_stop; start_supervisor ;;
  ensure) start_supervisor ;;
  --supervise) supervise ;;
  *) echo "usage: service.sh [start|stop|restart|ensure]" >&2; exit 2 ;;
esac
