#!/system/bin/sh
# Read-only manual sampler. Vendor battery units deliberately remain raw.
# Usage: sh sample.sh [seconds:10..3600] [output.csv]
seconds=${1:-600}
case "$seconds" in ''|*[!0-9]*) echo 'seconds must be an integer' >&2; exit 2 ;; esac
[ "$seconds" -ge 10 ] && [ "$seconds" -le 3600 ] || exit 2
out=${2:-/data/local/tmp/feather-sample.csv}
# Use shell built-in read instead of spawning cat|tr subshells (~20 forks/s -> 0 forks/s)
read_raw() {
  raw_v=""
  [ -r "$1" ] && IFS= read -r raw_v < "$1" 2>/dev/null
  raw_v=${raw_v%%,*}
  raw_v=${raw_v%$(printf '\r')}
}
battery=/sys/class/power_supply/battery
# Refuse overwrite to keep baseline measurements intact.
(set -C; : > "$out") 2>/dev/null || { echo 'output exists or cannot be created' >&2; exit 1; }
exec 3>"$out" || exit 1
printf 'uptime_s,capacity_raw,temp_raw,current_raw,voltage_raw,charge_counter_raw,status' >&3
for p in /sys/devices/system/cpu/cpufreq/policy*; do
  [ -d "$p" ] || continue
  n=${p##*/}
  printf ',%s_cur_khz,%s_max_khz' "$n" "$n" >&3
done
printf '\n' >&3
i=0
while [ "$i" -lt "$seconds" ]; do
  read -r uptime rest < /proc/uptime
  read_raw "$battery/capacity"; v_cap=$raw_v
  read_raw "$battery/temp"; v_tmp=$raw_v
  read_raw "$battery/current_now"; v_cur=$raw_v
  read_raw "$battery/voltage_now"; v_vlt=$raw_v
  read_raw "$battery/charge_counter"; v_cc=$raw_v
  read_raw "$battery/status"; v_st=$raw_v
  printf '%s,%s,%s,%s,%s,%s,%s' "$uptime" "$v_cap" "$v_tmp" "$v_cur" "$v_vlt" "$v_cc" "$v_st" >&3
  for p in /sys/devices/system/cpu/cpufreq/policy*; do
    [ -d "$p" ] || continue
    read_raw "$p/scaling_cur_freq"; v_cf=$raw_v
    read_raw "$p/scaling_max_freq"; v_mf=$raw_v
    printf ',%s,%s' "$v_cf" "$v_mf" >&3
  done
  printf '\n' >&3
  sleep 1
  i=$((i + 1))
done
exec 3>&-
echo "saved $out (raw battery units; no energy claim)"
