#!/system/bin/sh
# ============================================================================
#  exp_sm8850_sweetspot.sh —— Phase 1: SM8850 多场景候选甜点频率实机对比脚本
#
#  候选档位（严格按 SM8850 DVFS 拐点选取）：
#    S0_stock    : 原厂 WALT 全释放 (3628.8 / 4608.0 MHz) —— 参考基线
#    T1_eco      : 低频极省电段 (1440.0 / 1497.6 MHz)
#    T2_light    : 低-中能效段  (2112.0 / 2227.2 MHz)
#    T3_balanced : 黄金均衡段   (2496.0 / 2668.8 MHz)
#    T4_boundary : 高频边界段   (3033.6 / 3648.0 MHz)
#
#  每档覆盖 4 大代表场景（待机轻载 / 社交信息流滑动 / 后台4路并发+视频滑动 / 重载与游戏特征）：
#    采集 gfxinfo(掉帧/P50/P90/P95/P99/SlowUI/HighInput)、ftrace(UI唤醒延迟/迁移/调频)、
#    time_in_state(频率驻留)、cpuidle(深睡)、双传感功率(USB+2S电池)、壳温/结温、算力吞吐。
#
#  安全约束：仅运行于 /data/local/tmp/ft_phase1，零分区修改，退出自动恢复原厂与用户模块。
# ============================================================================
set -u

BASE=/data/local/tmp/ft_phase1
OUT="$BASE/out"
TRACE=/sys/kernel/tracing
P0=/sys/devices/system/cpu/cpufreq/policy0
P6=/sys/devices/system/cpu/cpufreq/policy6
MB="$BASE/sm8850_microbench"
BURNER_PIDS=
WAS_MOD_RUNNING=0

ts_ms() {
  awk '{printf "%d\n", $1 * 1000}' /proc/uptime 2>/dev/null || echo 0
}

stop_ftrace() {
  echo 0 > "$TRACE/tracing_on" 2>/dev/null || true
  for ev in sched/sched_wakeup sched/sched_switch sched/sched_migrate_task power/cpu_frequency; do
    echo 0 > "$TRACE/events/$ev/enable" 2>/dev/null || true
  done
}

start_ftrace() {
  stop_ftrace
  echo 8192 > "$TRACE/buffer_size_kb" 2>/dev/null || true
  : > "$TRACE/trace" 2>/dev/null || true
  for ev in sched/sched_wakeup sched/sched_switch sched/sched_migrate_task power/cpu_frequency; do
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

restore_stock_freq() {
  echo walt    > "$P0/scaling_governor" 2>/dev/null || true
  echo walt    > "$P6/scaling_governor" 2>/dev/null || true
  echo 384000  > "$P0/scaling_min_freq" 2>/dev/null || true
  echo 3628800 > "$P0/scaling_max_freq" 2>/dev/null || true
  echo 768000  > "$P6/scaling_min_freq" 2>/dev/null || true
  echo 4608000 > "$P6/scaling_max_freq" 2>/dev/null || true
}

cleanup() {
  kill_burners
  stop_ftrace
  restore_stock_freq
  if [ "$WAS_MOD_RUNNING" = "1" ] && [ -x /data/adb/modules/feather_tune/service.sh ]; then
    sh /data/adb/modules/feather_tune/service.sh start >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT INT TERM

# 若用户已安装并运行 FeatherTune，先干净暂停以获得无污染基线（退出时 trap 自动恢复）
if ps -A 2>/dev/null | grep -E 'feather|scx_feather' | grep -v grep >/dev/null 2>&1; then
  WAS_MOD_RUNNING=1
  if [ -f /data/adb/modules/feather_tune/service.sh ]; then
    sh /data/adb/modules/feather_tune/service.sh stop >/dev/null 2>&1 || true
    sleep 1
  fi
fi
restore_stock_freq
sleep 1

rm -rf "$OUT"
mkdir -p "$OUT"
[ -f "$MB" ] && chmod 0755 "$MB"

snap_sys() {
  dir="$1"; tag="$2"
  f="$dir/${tag}.snap"
  {
    echo "TS_MS=$(ts_ms)"
    echo "SCX_STATE=$(cat /sys/kernel/sched_ext/state 2>/dev/null)"
    echo "GOV0=$(cat "$P0/scaling_governor" 2>/dev/null)"
    echo "GOV6=$(cat "$P6/scaling_governor" 2>/dev/null)"
    echo "MAX0=$(cat "$P0/scaling_max_freq" 2>/dev/null)"
    echo "MAX6=$(cat "$P6/scaling_max_freq" 2>/dev/null)"
    echo "VBUS_UV=$(cat /sys/class/power_supply/usb/voltage_now 2>/dev/null || echo 0)"
    echo "IBUS_UA=$(cat /sys/class/power_supply/usb/current_now 2>/dev/null || echo 0)"
    echo "BATT_UV=$(cat /sys/class/power_supply/battery/voltage_now 2>/dev/null || echo 0)"
    echo "BATT_MA=$(cat /sys/class/power_supply/battery/current_now 2>/dev/null || echo 0)"
    echo "BATT_CAP=$(cat /sys/class/power_supply/battery/capacity 2>/dev/null || echo 0)"
    echo "SHELL_MC=$(cat /sys/class/thermal/thermal_zone62/temp 2>/dev/null || echo 0)"
    echo "CPU0_MC=$(cat /sys/class/thermal/thermal_zone10/temp 2>/dev/null || echo 0)"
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
  } > "$f"
}

run_tier() {
  tier="$1"; max0="$2"; max6="$3"
  d="$OUT/$tier"
  mkdir -p "$d"
  restore_stock_freq
  echo "$max0" > "$P0/scaling_max_freq" 2>/dev/null || true
  echo "$max6" > "$P6/scaling_max_freq" 2>/dev/null || true
  echo "TIER=$tier REQ0=$max0 REQ6=$max6 EFF0=$(cat $P0/scaling_max_freq) EFF6=$(cat $P6/scaling_max_freq) SCX=$(cat /sys/kernel/sched_ext/state)" | tee "$d/meta.txt"

  input keyevent 224 >/dev/null 2>&1 || true
  am start -W -n com.android.settings/.Settings >/dev/null 2>&1 || true
  sleep 1.5

  # 1. 待机/轻载 (10s，跨越 2 个 5s 电量计刷新窗)
  snap_sys "$d" idle_start
  : > "$d/idle_pwr.csv"
  k=0
  while [ "$k" -lt 4 ]; do
    sleep 2.5
    printf '%s,%s,%s,%s,%s,%s\n' \
      "$(ts_ms)" \
      "$(cat /sys/class/power_supply/usb/voltage_now 2>/dev/null || echo 0)" \
      "$(cat /sys/class/power_supply/usb/current_now 2>/dev/null || echo 0)" \
      "$(cat /sys/class/power_supply/battery/voltage_now 2>/dev/null || echo 0)" \
      "$(cat /sys/class/power_supply/battery/current_now 2>/dev/null || echo 0)" \
      "$(cat /sys/class/thermal/thermal_zone62/temp 2>/dev/null || echo 0)" >> "$d/idle_pwr.csv"
    k=$((k + 1))
  done
  snap_sys "$d" idle_end

  # 2. 社交/信息流连续滑动 (12 flings + gfxinfo + 3.4s ftrace)
  dumpsys gfxinfo com.android.settings reset >/dev/null 2>&1 || true
  snap_sys "$d" scroll_start
  start_ftrace
  s=0
  while [ "$s" -lt 12 ]; do
    if [ $((s % 2)) -eq 0 ]; then
      input swipe 636 2200 636 650 180 >/dev/null 2>&1
    else
      input swipe 636 750 636 2200 180 >/dev/null 2>&1
    fi
    sleep 0.30
    if [ "$s" -eq 5 ]; then
      stop_ftrace
      cat "$TRACE/trace" > "$d/scroll_trace.txt" 2>/dev/null || true
    fi
    s=$((s + 1))
  done
  snap_sys "$d" scroll_end
  dumpsys gfxinfo com.android.settings framestats > "$d/scroll_gfx.txt" 2>&1 || true

  # 3. 后台并发 + 前台滑动 (4路后台任务 + 10 flings)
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
  sleep 0.4
  snap_sys "$d" cont_start
  start_ftrace
  s=0
  while [ "$s" -lt 10 ]; do
    if [ $((s % 2)) -eq 0 ]; then
      input swipe 636 2200 636 650 180 >/dev/null 2>&1
    else
      input swipe 636 750 636 2200 180 >/dev/null 2>&1
    fi
    sleep 0.30
    if [ "$s" -eq 4 ]; then
      stop_ftrace
      cat "$TRACE/trace" > "$d/cont_trace.txt" 2>/dev/null || true
    fi
    s=$((s + 1))
  done
  snap_sys "$d" cont_end
  dumpsys gfxinfo com.android.settings framestats > "$d/cont_gfx.txt" 2>&1 || true
  kill_burners
  sleep 1.2

  # 4. 重载与游戏特征混合基准（4T 1GB SHA-256 + 2T 超大核混合随机负载）
  snap_sys "$d" heavy_start
  t0=$(ts_ms)
  WPIDS=
  for w in 1 2 3 4; do
    ( dd if=/dev/zero bs=65536 count=4096 2>/dev/null | sha256sum >/dev/null 2>&1 ) &
    WPIDS="$WPIDS $!"
  done
  for wp in $WPIDS; do wait "$wp" 2>/dev/null || true; done
  t1=$(ts_ms)
  {
    echo "SHA4T_MS=$((t1 - t0))"
    if [ -x "$MB" ]; then
      echo "GAME_MIXED=$($MB mixed 6-7 120 2>/dev/null)"
      echo "PERF_COMP=$($MB compute 0-5 60 2>/dev/null)"
    fi
  } > "$d/heavy.txt"
  snap_sys "$d" heavy_end

  restore_stock_freq
  sleep 3
}

run_tier S0_stock    3628800 4608000
run_tier T1_eco      1440000 1497600
run_tier T2_light    2112000 2227200
run_tier T3_balanced 2496000 2668800
run_tier T4_boundary 3033600 3648000

echo "PHASE1_DONE"
