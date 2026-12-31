#!/system/bin/sh
# ============================================================================
#  bench_scx_ab.sh —— 一加 15 (SM8850 / ColorOS 17) v6.0 零硬限频可复现 A/B 基准脚本
#
#  安全约束：
#    - 仅在 /data/local/tmp/ft_bench 下运行，严禁修改任何系统/分区/已装模块文件；
#    - 无论正常退出或中途异常，trap 强制停进程、关闭 ftrace、卸载 sched_ext、
#      恢复 walt 调速器与原厂 cpuset，并在原模块本就运行时才将其恢复。
#
#  用法（root shell）：
#    sh /data/local/tmp/ft_bench/bench_scx_ab.sh stock
#    sh /data/local/tmp/ft_bench/bench_scx_ab.sh iter1   # 零硬限频 Hub + 弹性 scx_feather (core_alloc=0)
#    sh /data/local/tmp/ft_bench/bench_scx_ab.sh iter2   # 零硬限频 Hub + 弹性 scx_feather + Scene 核心分配 (core_alloc=1)
#    sh /data/local/tmp/ft_bench/bench_scx_ab.sh iter3   # 迭代调优轮次（同 iter2，使用重编二进制或调优参数）
# ============================================================================
set -u

MODE="${1:-stock}"
BASE=/data/local/tmp/ft_bench
OUT="$BASE/out_$MODE"
TRACE=/sys/kernel/tracing
P0=/sys/devices/system/cpu/cpufreq/policy0
P6=/sys/devices/system/cpu/cpufreq/policy6

FEATHER_PID=
BURNER_PIDS=
WAS_MOD_RUNNING=0
ORIG_TOP=$(cat /dev/cpuset/top-app/cpus 2>/dev/null || echo 0-7)
ORIG_FG=$(cat /dev/cpuset/foreground/cpus 2>/dev/null || echo 0-7)
ORIG_BG=$(cat /dev/cpuset/background/cpus 2>/dev/null || echo 0-5)
ORIG_SBG=$(cat /dev/cpuset/system-background/cpus 2>/dev/null || echo 0-5)

ts_ms() {
  awk '{printf "%d\n", $1 * 1000}' /proc/uptime 2>/dev/null || echo 0
}

stop_ftrace() {
  echo 0 > "$TRACE/tracing_on" 2>/dev/null || true
  for ev in sched/sched_wakeup sched/sched_switch sched/sched_migrate_task power/cpu_frequency power/cpu_idle; do
    echo 0 > "$TRACE/events/$ev/enable" 2>/dev/null || true
  done
}

start_ftrace() {
  stop_ftrace
  echo 8192 > "$TRACE/buffer_size_kb" 2>/dev/null || true
  : > "$TRACE/trace" 2>/dev/null || true
  for ev in sched/sched_wakeup sched/sched_switch sched/sched_migrate_task power/cpu_frequency power/cpu_idle; do
    echo 1 > "$TRACE/events/$ev/enable" 2>/dev/null || true
  done
  echo 1 > "$TRACE/tracing_on" 2>/dev/null || true
}

kill_burners() {
  for bp in $BURNER_PIDS; do
    kill -9 "$bp" 2>/dev/null || true
  done
  BURNER_PIDS=
}

cleanup() {
  kill_burners
  stop_ftrace
  if [ -n "$FEATHER_PID" ]; then
    kill "$FEATHER_PID" 2>/dev/null || true
    i=0
    while [ "$i" -lt 40 ]; do
      kill -0 "$FEATHER_PID" 2>/dev/null || break
      sleep 0.1
      i=$((i + 1))
    done
    kill -9 "$FEATHER_PID" 2>/dev/null || true
    wait "$FEATHER_PID" 2>/dev/null || true
    FEATHER_DATA="$BASE/data" FEATHER_MODDIR="$BASE/mod" "$BASE/feather" journal-restore >/dev/null 2>&1 || true
  fi
  echo walt > "$P0/scaling_governor" 2>/dev/null || true
  echo walt > "$P6/scaling_governor" 2>/dev/null || true
  echo "$ORIG_TOP" > /dev/cpuset/top-app/cpus 2>/dev/null || true
  echo "$ORIG_FG"  > /dev/cpuset/foreground/cpus 2>/dev/null || true
  echo "$ORIG_BG"  > /dev/cpuset/background/cpus 2>/dev/null || true
  echo "$ORIG_SBG" > /dev/cpuset/system-background/cpus 2>/dev/null || true
  if [ "$WAS_MOD_RUNNING" = "1" ] && [ -f /data/adb/modules/feather_tune/service.sh ]; then
    sh /data/adb/modules/feather_tune/service.sh start >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT INT TERM

# 若已装模块正在运行，先干净暂停并在退出时恢复
if ps -A 2>/dev/null | grep -E 'featherd-daemon|scx_feather' | grep -v grep >/dev/null 2>&1; then
  WAS_MOD_RUNNING=1
  if [ -f /data/adb/modules/feather_tune/service.sh ]; then
    sh /data/adb/modules/feather_tune/service.sh stop >/dev/null 2>&1 || true
    sleep 1
  fi
fi

snap_sys() {
  tag="$1"
  f="$OUT/${tag}.snap"
  {
    echo "TS_MS=$(ts_ms)"
    echo "SCX_STATE=$(cat /sys/kernel/sched_ext/state 2>/dev/null)"
    echo "SCX_OPS=$(cat /sys/kernel/sched_ext/root/ops 2>/dev/null)"
    echo "GOV0=$(cat "$P0/scaling_governor" 2>/dev/null)"
    echo "GOV6=$(cat "$P6/scaling_governor" 2>/dev/null)"
    echo "MAX0=$(cat "$P0/scaling_max_freq" 2>/dev/null)"
    echo "MAX6=$(cat "$P6/scaling_max_freq" 2>/dev/null)"
    echo "MIN0=$(cat "$P0/scaling_min_freq" 2>/dev/null)"
    echo "MIN6=$(cat "$P6/scaling_min_freq" 2>/dev/null)"
    echo "CPUSET_TOP=$(cat /dev/cpuset/top-app/cpus 2>/dev/null)"
    echo "CPUSET_FG=$(cat /dev/cpuset/foreground/cpus 2>/dev/null)"
    echo "CPUSET_BG=$(cat /dev/cpuset/background/cpus 2>/dev/null)"
    echo "CPUSET_SBG=$(cat /dev/cpuset/system-background/cpus 2>/dev/null)"
    echo "VBUS_UV=$(cat /sys/class/power_supply/usb/voltage_now 2>/dev/null || echo 0)"
    echo "IBUS_UA=$(cat /sys/class/power_supply/usb/current_now 2>/dev/null || echo 0)"
    echo "BATT_CAP=$(cat /sys/class/power_supply/battery/capacity 2>/dev/null)"
    echo "BATT_STAT=$(cat /sys/class/power_supply/battery/status 2>/dev/null)"
    echo "BATT_UV=$(cat /sys/class/power_supply/battery/voltage_now 2>/dev/null)"
    echo "BATT_MA=$(cat /sys/class/power_supply/battery/current_now 2>/dev/null)"
    echo "BATT_T01=$(cat /sys/class/power_supply/battery/temp 2>/dev/null)"
    echo "SHELL_MC=$(cat /sys/class/thermal/thermal_zone62/temp 2>/dev/null)"
    echo "CPU0_MC=$(cat /sys/class/thermal/thermal_zone10/temp 2>/dev/null)"
    echo "LOADAVG=$(cat /proc/loadavg 2>/dev/null)"
    echo "---TIS0---"
    cat "$P0/stats/time_in_state" 2>/dev/null
    echo "---TIS6---"
    cat "$P6/stats/time_in_state" 2>/dev/null
    echo "---IDLE---"
    for c in 0 1 2 3 4 5 6 7; do
      s0t=$(cat "/sys/devices/system/cpu/cpu$c/cpuidle/state0/time" 2>/dev/null || echo 0)
      s0u=$(cat "/sys/devices/system/cpu/cpu$c/cpuidle/state0/usage" 2>/dev/null || echo 0)
      s1t=$(cat "/sys/devices/system/cpu/cpu$c/cpuidle/state1/time" 2>/dev/null || echo 0)
      s1u=$(cat "/sys/devices/system/cpu/cpu$c/cpuidle/state1/usage" 2>/dev/null || echo 0)
      echo "cpu$c $s0t $s0u $s1t $s1u"
    done
    echo "---SCHEDSTAT---"
    grep '^cpu' /proc/schedstat 2>/dev/null
  } > "$f"
}

run_cli() {
  FEATHER_DATA="$BASE/data" FEATHER_MODDIR="$BASE/mod" FEATHER_SCX_BIN="$BASE/scx_feather" "$BASE/feather" "$@"
}

rm -rf "$OUT"
mkdir -p "$OUT"

IS_DAEMON=0
if [ "$MODE" != "stock" ]; then
  IS_DAEMON=1
  rm -rf "$BASE/data" "$BASE/mod"
  mkdir -p "$BASE/data" "$BASE/mod/bin" "$BASE/mod/etc"
  for f in config.ini games.conf corealloc.conf apps.conf labels.conf; do
    [ -f "$BASE/$f" ] && cp "$BASE/$f" "$BASE/data/$f"
  done
  # 按实验轮次切换 core_alloc 开关（隔离变量）
  if [ "$MODE" = "iter1" ] || [ "$MODE" = "iter3_noca" ]; then
    sed -i 's/^core_alloc=.*/core_alloc=0/' "$BASE/data/config.ini"
  elif [ "$MODE" = "iter2" ] || [ "$MODE" = "iter3" ] || [ "$MODE" = "scx" ]; then
    sed -i 's/^core_alloc=.*/core_alloc=1/' "$BASE/data/config.ini"
  fi
  cp "$BASE/data/"* "$BASE/mod/etc/"
  chmod 0755 "$BASE/feather" "$BASE/scx_feather"

  FEATHER_DATA="$BASE/data" \
  FEATHER_MODDIR="$BASE/mod" \
  FEATHER_SCX_BIN="$BASE/scx_feather" \
    "$BASE/feather" run > "$OUT/daemon.log" 2>&1 &
  FEATHER_PID=$!

  i=0
  while [ "$i" -lt 60 ]; do
    st=$(cat /sys/kernel/sched_ext/state 2>/dev/null)
    g0=$(cat "$P0/scaling_governor" 2>/dev/null)
    [ "$st" = "enabled" ] && [ "$g0" = "schedutil" ] && break
    sleep 0.1
    i=$((i + 1))
  done
  echo "BOOT($MODE): state=$(cat /sys/kernel/sched_ext/state) ops=$(cat /sys/kernel/sched_ext/root/ops 2>/dev/null) g0=$(cat "$P0/scaling_governor") g6=$(cat "$P6/scaling_governor") max0=$(cat "$P0/scaling_max_freq") max6=$(cat "$P6/scaling_max_freq") bg_cpus=$(cat /dev/cpuset/background/cpus 2>/dev/null)" | tee "$OUT/meta.txt"
  run_cli status >> "$OUT/meta.txt" 2>&1 || true
else
  echo "BOOT(stock): state=$(cat /sys/kernel/sched_ext/state) g0=$(cat "$P0/scaling_governor") g6=$(cat "$P6/scaling_governor") max0=$(cat "$P0/scaling_max_freq") max6=$(cat "$P6/scaling_max_freq") bg_cpus=$(cat /dev/cpuset/background/cpus 2>/dev/null)" | tee "$OUT/meta.txt"
fi

# 保证亮屏并进入系统设置页（固定前景基准，避免锁屏或动态广告页干扰）
input keyevent 224 >/dev/null 2>&1 || true
am start -W -n com.android.settings/.Settings >/dev/null 2>&1 || am start -W com.android.settings >/dev/null 2>&1 || true
sleep 3

# ---- Phase 1: 亮屏静止轻载 (12s) ----
echo "[$MODE] Phase 1: idle (12s)..."
snap_sys idle_start
: > "$OUT/idle_samples.csv"
k=0
while [ "$k" -lt 6 ]; do
  sleep 2
  printf '%s,%s,%s,%s,%s,%s,%s,%s,%s\n' \
    "$(ts_ms)" \
    "$(cat "$P0/scaling_cur_freq" 2>/dev/null)" \
    "$(cat "$P6/scaling_cur_freq" 2>/dev/null)" \
    "$(cat /sys/class/power_supply/battery/voltage_now 2>/dev/null)" \
    "$(cat /sys/class/power_supply/battery/current_now 2>/dev/null)" \
    "$(cat /sys/class/thermal/thermal_zone62/temp 2>/dev/null)" \
    "$(cat /sys/class/thermal/thermal_zone10/temp 2>/dev/null)" \
    "$(cat /sys/class/power_supply/usb/voltage_now 2>/dev/null || echo 0)" \
    "$(cat /sys/class/power_supply/usb/current_now 2>/dev/null || echo 0)" >> "$OUT/idle_samples.csv"
  k=$((k + 1))
done
snap_sys idle_end
[ "$IS_DAEMON" = "1" ] && { echo "=== HUB_IDLE ===" >> "$OUT/hub_trace.txt"; run_cli hub >> "$OUT/hub_trace.txt" 2>&1 || true; }

# ---- Phase 2: 交互滑动 (Settings 12 次快速滑动 + ftrace + gfxinfo) ----
echo "[$MODE] Phase 2: scroll (12 flings + ftrace)..."
dumpsys gfxinfo com.android.settings reset >/dev/null 2>&1 || true
snap_sys scroll_start
start_ftrace
s=0
while [ "$s" -lt 12 ]; do
  if [ $((s % 2)) -eq 0 ]; then
    input swipe 636 2200 636 650 180 >/dev/null 2>&1
  else
    input swipe 636 750 636 2200 180 >/dev/null 2>&1
  fi
  sleep 0.35
  if [ "$s" -eq 5 ]; then
    stop_ftrace
    cat "$TRACE/trace" > "$OUT/scroll_trace.txt" 2>/dev/null || true
  fi
  s=$((s + 1))
done
snap_sys scroll_end
dumpsys gfxinfo com.android.settings framestats > "$OUT/scroll_gfx.txt" 2>&1 || true
[ "$IS_DAEMON" = "1" ] && { echo "=== HUB_SCROLL ===" >> "$OUT/hub_trace.txt"; run_cli hub >> "$OUT/hub_trace.txt" 2>&1 || true; }

# ---- Phase 3: 瞬态应用冷启动 (3 轮 x 2 应用) ----
echo "[$MODE] Phase 3: launch (3 cold rounds x 2 apps)..."
: > "$OUT/launch.txt"
for round in 1 2 3; do
  for pkg in com.coloros.calculator com.android.settings; do
    am force-stop "$pkg" >/dev/null 2>&1 || true
    sleep 0.8
    echo "=== ROUND=$round PKG=$pkg ===" >> "$OUT/launch.txt"
    if [ "$pkg" = "com.android.settings" ]; then
      am start -W -n com.android.settings/.Settings >> "$OUT/launch.txt" 2>&1 || am start -W "$pkg" >> "$OUT/launch.txt" 2>&1
    else
      am start -W -n com.coloros.calculator/com.android.calculator2.Calculator >> "$OUT/launch.txt" 2>&1 || \
        monkey -p "$pkg" -c android.intent.category.LAUNCHER 1 >/dev/null 2>&1
    fi
    sleep 0.8
  done
done

# ---- Phase 4: 复杂多任务与后台抢占（4 路 background cgroup CPU 满载 + 前台 Settings 12 次滑动）----
echo "[$MODE] Phase 4: background contention + scroll..."
am start -W -n com.android.settings/.Settings >/dev/null 2>&1 || true
sleep 1
dumpsys gfxinfo com.android.settings reset >/dev/null 2>&1 || true

b=0
while [ "$b" -lt 4 ]; do
  ( md5sum /dev/zero >/dev/null 2>&1 ) &
  bp=$!
  BURNER_PIDS="$BURNER_PIDS $bp"
  echo "$bp" > /dev/cpuctl/background/cgroup.procs 2>/dev/null || true
  echo "$bp" > /dev/cpuset/background/cgroup.procs 2>/dev/null || true
  b=$((b + 1))
done
sleep 0.5

snap_sys contention_start
start_ftrace
s=0
while [ "$s" -lt 12 ]; do
  if [ $((s % 2)) -eq 0 ]; then
    input swipe 636 2200 636 650 180 >/dev/null 2>&1
  else
    input swipe 636 750 636 2200 180 >/dev/null 2>&1
  fi
  sleep 0.35
  if [ "$s" -eq 5 ]; then
    stop_ftrace
    cat "$TRACE/trace" > "$OUT/contention_trace.txt" 2>/dev/null || true
  fi
  s=$((s + 1))
done
snap_sys contention_end
dumpsys gfxinfo com.android.settings framestats > "$OUT/contention_gfx.txt" 2>&1 || true
[ "$IS_DAEMON" = "1" ] && { echo "=== HUB_CONT ===" >> "$OUT/hub_trace.txt"; run_cli hub >> "$OUT/hub_trace.txt" 2>&1 || true; }
kill_burners
sleep 2

# ---- Phase 5: 持续重载计算（4 线程并发 1GB SHA-256，校验零硬限频无性能回归）----
echo "[$MODE] Phase 5: sustained 4-thread compute..."
snap_sys compute_start
t0=$(ts_ms)
WPIDS=
for w in 1 2 3 4; do
  ( dd if=/dev/zero bs=65536 count=4096 2>/dev/null | sha256sum >/dev/null 2>&1 ) &
  WPIDS="$WPIDS $!"
done
for wp in $WPIDS; do
  wait "$wp" 2>/dev/null || true
done
t1=$(ts_ms)
snap_sys compute_end
echo "COMPUTE_ELAPSED_MS=$((t1 - t0))" > "$OUT/compute.txt"

if [ "$IS_DAEMON" = "1" ]; then
  {
    echo "=== SCX_STATS_AFTER_BENCH ==="
    run_cli scx 2>&1 || true
    echo "=== COREALLOC_STATUS ==="
    run_cli corealloc 2>&1 || true
    echo "=== MARKDOWN_LOG_TAIL ==="
    run_cli log 25 2>&1 || true
    echo "=== HANDOFF_GAME_OFFICIAL ==="
    run_cli mode game 2>&1 || true
    sleep 0.5
    echo "state=$(cat /sys/kernel/sched_ext/state) g0=$(cat "$P0/scaling_governor") g6=$(cat "$P6/scaling_governor") bg_cpus=$(cat /dev/cpuset/background/cpus 2>/dev/null)"
    echo "=== HANDOFF_GAME_SCX ==="
    run_cli set game_mode scx 2>&1 || true
    sleep 0.6
    echo "state=$(cat /sys/kernel/sched_ext/state) ops=$(cat /sys/kernel/sched_ext/root/ops 2>/dev/null) g0=$(cat "$P0/scaling_governor") g6=$(cat "$P6/scaling_governor")"
    echo "=== HANDOFF_BACK_AUTO ==="
    run_cli set game_mode official 2>&1 || true
    run_cli mode auto 2>&1 || true
    sleep 0.5
    echo "state=$(cat /sys/kernel/sched_ext/state) ops=$(cat /sys/kernel/sched_ext/root/ops 2>/dev/null) g0=$(cat "$P0/scaling_governor") g6=$(cat "$P6/scaling_governor") bg_cpus=$(cat /dev/cpuset/background/cpus 2>/dev/null)"
  } > "$OUT/handoff.txt"
fi

echo "[$MODE] DONE."
