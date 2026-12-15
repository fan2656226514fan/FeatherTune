#!/bin/sh
# 构造一棵假的 Android 文件树，在 PC 上跑真二进制
# 用法: sh mkfake.sh <dir>
set -e
ROOT=${1:-$(dirname "$0")/fake}
rm -rf "$ROOT"
mkdir -p "$ROOT"

mkf() { mkdir -p "$(dirname "$1")"; printf '%s\n' "$2" > "$1"; }

# ---------------- cpufreq: policy0 = CPU0-5(性能簇), policy6 = CPU6-7(超大核)
C="$ROOT/sys/devices/system/cpu"
mkf "$C/cpufreq/policy0/cpuinfo_max_freq" 3628800
mkf "$C/cpufreq/policy0/cpuinfo_min_freq" 384000
mkf "$C/cpufreq/policy0/scaling_max_freq" 3628800
mkf "$C/cpufreq/policy0/scaling_min_freq" 384000
mkf "$C/cpufreq/policy0/scaling_cur_freq" 1305600
mkf "$C/cpufreq/policy0/scaling_governor" walt
mkf "$C/cpufreq/policy0/affected_cpus" "0 1 2 3 4 5"
mkf "$C/cpufreq/policy0/scaling_available_frequencies" "384000 787200 1305600 1555200 1900800 2246400 2611200 2880000 3244800 3628800"
mkf "$C/cpu0/cpu_capacity" 762
mkf "$C/cpufreq/policy6/cpuinfo_max_freq" 4608000
mkf "$C/cpufreq/policy6/cpuinfo_min_freq" 384000
mkf "$C/cpufreq/policy6/scaling_max_freq" 4608000
mkf "$C/cpufreq/policy6/scaling_min_freq" 384000
mkf "$C/cpufreq/policy6/scaling_cur_freq" 1017600
mkf "$C/cpufreq/policy6/scaling_governor" walt
mkf "$C/cpufreq/policy6/affected_cpus" "6 7"
mkf "$C/cpufreq/policy6/scaling_available_frequencies" "384000 787200 1017600 1305600 1555200 1900800 2246400 2611200 2880000 3244800 3628800 4000000 4608000"
mkf "$C/cpu6/cpu_capacity" 1024

mkf "$ROOT/sys/class/graphics/fb0/modes" "U:1080x2354p-165"

# ---------------- 背光 / 电池
mkf "$ROOT/sys/class/backlight/panel0-backlight/brightness" 120
PS="$ROOT/sys/class/power_supply/battery"
mkf "$PS/capacity" 78
mkf "$PS/temp" 330
mkf "$PS/status" Discharging
mkf "$PS/constant_charge_current_max" 6000000
mkf "$PS/input_suspend" 0
mkf "$PS/voltage_now" 4247000
mkf "$PS/current_now" -4421
mkf "$PS/voltage_max" 8900000
U="$ROOT/sys/class/power_supply/usb"
mkf "$U/online" 1
mkf "$U/voltage_max" 20000000
mkf "$U/current_max" 3250000
DTD="$ROOT/sys/firmware/devicetree/base/oplus,chg"
mkdir -p "$DTD"
printf '\000\000\000\002' > "$DTD/oplus,batt_num"

# ---------------- hmbird sysctl（读回格式与内核一致）
H="$ROOT/proc/sys/hmbird_II"
mkf "$H/coefficient" "1024 1024 "
mkf "$H/perf_high_ratio" "60 60 "
mkf "$H/cpus_reserved" "cpus_reserved=0xf0"
mkf "$H/frame_per_sec" 120
mkf "$H/heavy_boost" "type=0, bottom_perf=400, boost_weight=140"
for n in prefer_cpu prefer_cluster prefer_preempt prefer_idle set_uclamp; do mkf "$H/$n" ""; done

# ---------------- WALT
W="$ROOT/proc/sys/walt"
mkf "$W/input_boost_ms" 40
mkf "$W/sched_boost_on_input" 1
mkf "$W/sched_boost" 0
mkf "$W/sched_upmigrate" 762
mkf "$W/sched_downmigrate" 500
TT="$ROOT/sys/devices/platform/soc/oplus-touch-boost/touch_boost"
mkf "$TT/touch_boost_ms" 300

# ---------------- cgroup（cpuset 与 cpuctl 同一棵树）
for g in top-app foreground background system-background; do
  mkf "$ROOT/sys/fs/cgroup/$g/cpu.uclamp.max" "max"
  mkf "$ROOT/sys/fs/cgroup/$g/cpuset.cpus" "0-7"
done

# ---------------- 进程：4242=游戏 5555=普通应用 1111=systemui（常驻，adj<0）
proc() { # pid 包名 adj
  mkf "$ROOT/proc/$1/cmdline" "$2"
  mkf "$ROOT/proc/$1/oom_score_adj" "$3"
  mkf "$ROOT/proc/$1/task/$1/comm" "$(echo "$2" | cut -c1-15)"
}
proc 4242 com.test.game 0
proc 5555 com.test.app 0
proc 1111 com.android.systemui -800
for t in "4300 RenderThread" "4301 UnityMain" "4302 AudioTrack" "4305 UnityGfxDeviceW" "4306 GfxRenderWorker" "4307 Job.worker 0"; do
  tid=${t%% *}; name=${t#* }
  mkf "$ROOT/proc/4242/task/$tid/comm" "$name"
done
mkf "$ROOT/sys/fs/cgroup/top-app/cgroup.procs" "1111
4242"

# ---------------- 输入设备：event0=触摸屏(ABS_MT_X/Y) event1=电源键(KEY_POWER)
I="$ROOT/sys/class/input"
mkf "$I/event0/device/name" "fake_touch"
mkf "$I/event0/device/capabilities/abs" "60000000000000"
mkf "$I/event0/device/capabilities/key" "400 0 0 0 0 0"
mkf "$I/event1/device/name" "fake_pwrkey"
mkf "$I/event1/device/capabilities/abs" "0"
mkf "$I/event1/device/capabilities/key" "10000000000000 0"
mkdir -p "$ROOT/dev/input"
mkfifo "$ROOT/dev/input/event0" "$ROOT/dev/input/event1"

echo "fake tree ready: $ROOT"
