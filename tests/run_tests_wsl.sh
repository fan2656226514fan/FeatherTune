#!/bin/bash
# ============================================================================
#  FeatherTune v2 端到端回归：Linux/WSL 里跑真二进制 + 假文件树
#    bash tests/run_tests_wsl.sh            （自动用 rustc 编译 x86 版）
#    FEATHER_TEST_BIN=/path/feather bash tests/run_tests_wsl.sh
#  覆盖：拓扑/掩码、前台识别(cgroup+adj)、场景迟滞、启动窗口、触控感知、
#        温控读回语义、漂移、纯 UNIX socket(零端口)、Markdown 日志、厂商 boost、激进档线程属性、
#        熄屏/电源键、崩溃回放(还原日志)、纯调度零控充边界、图标与注入防护、停止标记
# ============================================================================
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
PROJ="$(dirname "$HERE")"
T=$(mktemp -d /tmp/feather-e2e.XXXXXX)
FAKE="$T/fake"; DATA="$T/data"; MOD="$T/module"
BIN="${FEATHER_TEST_BIN:-$T/feather}"
PASS=0; FAIL=0
ok()   { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$1"; }
bad()  { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s   [%s]\n' "$1" "${2:-}"; }
check(){ if eval "$2"; then ok "$1"; else bad "$1" "${3:-}"; fi; }
S()    { "$BIN" status 2>/dev/null; }
get()  { S | sed -n "s/^$1=//p" | head -1; }
# wait_eval <秒> <表达式>
wait_eval(){ local n=0 lim=$(( $1 * 10 )); while [ "$n" -lt "$lim" ]; do eval "$2" && return 0; sleep 0.1; n=$((n+1)); done; return 1; }
P0="$FAKE/sys/devices/system/cpu/cpufreq/policy0"
P6="$FAKE/sys/devices/system/cpu/cpufreq/policy6"
CG="$FAKE/sys/fs/cgroup"
rd(){ cat "$1" 2>/dev/null; }
ev(){ python3 -c 'import struct,sys
f=open(sys.argv[1],"wb",0)
f.write(struct.pack("<qqHHi",0,0,int(sys.argv[2]),int(sys.argv[3]),int(sys.argv[4]))+struct.pack("<qqHHi",0,0,0,0,0))' "$@"; }
touch_down(){ ev "$FAKE/dev/input/event0" 1 330 1; }
touch_up(){ ev "$FAKE/dev/input/event0" 1 330 0; }
power_key(){ ev "$FAKE/dev/input/event1" 1 116 1; }
fg_set(){ printf '%s\n' "$@" > "$CG/top-app/cgroup.procs"; }

echo "== 0. 构建 =="
if [ -z "${FEATHER_TEST_BIN:-}" ]; then
  RUSTC=$(command -v rustc || echo "$HOME/.cargo/bin/rustc")
  "$RUSTC" --edition 2021 -O "$PROJ/rust/main.rs" -o "$BIN" 2>"$T/build.log" || { cat "$T/build.log"; exit 1; }
fi
check "二进制可执行" '"$BIN" version | grep -qE "^v[0-9]+\."' "$("$BIN" version 2>&1)"
sh "$HERE/mkfake.sh" "$FAKE" >/dev/null || exit 1
echo 1 > "$FAKE/proc/sys/walt/sched_boost"   # 瞬态节点：模块绝不能碰
mkdir -p "$DATA" "$MOD/etc" "$T/fakebin"
cp "$PROJ"/module/etc/*.conf "$PROJ/module/etc/config.ini" "$DATA/"
cp "$PROJ"/module/etc/*.conf "$PROJ/module/etc/config.ini" "$MOD/etc/"
echo "com.test.game" >> "$DATA/games.conf"
sed -i 's/^log_level=.*/log_level=2/; s/^boost_ms=.*/boost_ms=1000/; s/^touch_hold_ms=.*/touch_hold_ms=500/' "$DATA/config.ini"
for t in dumpsys settings getprop; do printf '#!/bin/sh\nexit 0\n' > "$T/fakebin/$t"; chmod +x "$T/fakebin/$t"; done
export FEATHER_DATA="$DATA" FEATHER_MODDIR="$MOD" FEATHER_WEBROOT="$PROJ/module/webroot"
export FEATHER_CPU_ROOT="$FAKE/sys/devices/system/cpu" FEATHER_CGROUP_ROOT="$CG" FEATHER_CPUCTL_ROOT="$CG"
export FEATHER_SYS_ROOT="$FAKE/sys" FEATHER_PROC_ROOT="$FAKE/proc" FEATHER_DEV_ROOT="$FAKE/dev"
export FEATHER_HMBIRD_SYS="$FAKE/proc/sys/hmbird_II" FEATHER_WR_TRACE="$DATA/wr.trace"
export PATH="$T/fakebin:$PATH"

echo "== 1. 无守护进程的 CLI =="
out=$(S)
check "识别 prime=policy6" 'echo "$out" | grep -q "^prime_policy=policy6:4608000"' "$(echo "$out" | grep prime_policy)"
check "runner=stopped" 'echo "$out" | grep -q "^runner=stopped"' ""
M=$("$BIN" masks)
check "掩码按拓扑换算" 'echo "$M" | grep -q "perf=0x3f prime=0xc0 prime1=0x80 prime2=0x40"' "$(echo "$M" | grep targets)"
check "守护进程亲和=最低容量簇前两核" 'echo "$M" | grep -q "^daemon_mask=0x3"' "$(echo "$M" | grep daemon_mask)"
T44="$T/topo44"
for p in "policy0 3200000 0 1 2 3" "policy4 4608000 4 5 6 7"; do
  set -- $p; d="$T44/sys/devices/system/cpu/cpufreq/$1"; mkdir -p "$d"
  echo "$2" > "$d/cpuinfo_max_freq"; echo 1000000 > "$d/cpuinfo_min_freq"; shift 2; echo "$*" > "$d/affected_cpus"
done
M44=$(FEATHER_DATA="$T/d44" FEATHER_CPU_ROOT="$T44/sys/devices/system/cpu" "$BIN" masks)
check "4+4 拓扑 perf=0xf prime=0xf0" 'echo "$M44" | grep -q "perf=0xf prime=0xf0"' "$(echo "$M44" | grep targets)"
out=$("$BIN" set intensity 55)
check "离线 set 只写配置不碰硬件" 'echo "$out" | grep -q "daemon=down" && grep -qx "intensity=55" "$DATA/config.ini" && [ "$(rd $P0/scaling_max_freq)" = 3628800 ]' "$out"
"$BIN" set intensity 50 >/dev/null
out=$("$BIN" set evil_key 1); rc=$?
check "未知配置键被拒绝" '[ "$rc" != 0 ] && echo "$out" | grep -q "err=unknown_key"' "$out rc=$rc"
out=$("$BIN" set intensity 999)
check "越界取值被拒绝" 'echo "$out" | grep -q "err=bad_value" && grep -qx "intensity=50" "$DATA/config.ini"' "$out"

echo "== 2. 启动：前台游戏 =="
exec 7<>"$FAKE/dev/input/event0" 8<>"$FAKE/dev/input/event1"   # 保持写端，避免 FIFO EOF
"$BIN" run & DPID=$!
wait_eval 8 '[ "$(get profile)" = game ]'
out=$(S)
check "profile=game" 'echo "$out" | grep -qx "profile=game"' "$(echo "$out" | grep -E '^(profile|fg|reason)=')"
check "绕过 systemui(adj<0) 选中游戏" 'echo "$out" | grep -qx "fg=com.test.game" && echo "$out" | grep -qx "fg_source=1"' "$(echo "$out" | grep -E '^fg')"
check "游戏不压频" '[ "$(rd $P0/scaling_max_freq)" = 3628800 ] && [ "$(rd $P6/scaling_max_freq)" = 4608000 ]' "$(rd $P0/scaling_max_freq)"
check "official 不碰 uclamp/boost/hmbird" '[ "$(rd $CG/background/cpu.uclamp.max)" = max ] && [ "$(rd $FAKE/proc/sys/walt/input_boost_ms)" = 40 ] && [ "$(rd $FAKE/proc/sys/hmbird_II/frame_per_sec)" = 120 ]' ""
check "inotify / 触摸 / 电源键就绪" 'echo "$out" | grep -qx "inotify=1" && echo "$out" | grep -qx "touch_dev=1" && echo "$out" | grep -qx "key_dev=1"' "$(echo "$out" | grep -E '^(inotify|touch_dev|key_dev)=')"
check "控制 socket 0600" '[ -S "$DATA/control.sock" ] && [ "$(stat -c %a "$DATA/control.sock")" = 600 ]' ""

echo "== 3. 切到普通应用 → 日常 =="
fg_set 1111 5555
wait_eval 7 '[ "$(get profile)" = daily ]'
check "profile=daily" '[ "$(get profile)" = daily ]' "$(get reason)"
wait_eval 3 '[ "$(rd $P0/scaling_max_freq)" = 2611200 ]'
check "空闲上限 perf 72%→2611200 prime 62%→2611200" '[ "$(rd $P0/scaling_max_freq)" = 2611200 ] && [ "$(rd $P6/scaling_max_freq)" = 2611200 ]' "$(rd $P0/scaling_max_freq)/$(rd $P6/scaling_max_freq)"
check "uclamp bg/sys-bg/fg = 30/40/55，top-app 不动" '[ "$(rd $CG/background/cpu.uclamp.max)" = 30.00 ] && [ "$(rd $CG/system-background/cpu.uclamp.max)" = 40.00 ] && [ "$(rd $CG/foreground/cpu.uclamp.max)" = 55.00 ] && [ "$(rd $CG/top-app/cpu.uclamp.max)" = max ]' ""
check "还原日志已持久化" 'grep -q "^#feather-journal v1 boot=" "$DATA/.restore.journal" && grep -q "scaling_max_freq	3628800" "$DATA/.restore.journal"' "$(head -3 "$DATA/.restore.journal" 2>/dev/null)"
mkdir -p "$FAKE/proc/6666/task/6666"; echo com.test.other > "$FAKE/proc/6666/cmdline"; echo 0 > "$FAKE/proc/6666/oom_score_adj"
fg_set 1111 6666
check "切换应用 → 启动窗口立即放开（inotify）" 'wait_eval 1 "[ \"\$(rd $P0/scaling_max_freq)\" = 3628800 ]"' "$(rd $P0/scaling_max_freq)"
check "启动窗口到期 → 恢复空闲上限" 'wait_eval 3 "[ \"\$(rd $P0/scaling_max_freq)\" = 2611200 ]"' "$(rd $P0/scaling_max_freq)"

echo "== 4. 触控感知 =="
touch_down
check "按下 → 放开上限" 'wait_eval 1 "[ \"\$(rd $P0/scaling_max_freq)\" = 3628800 ] && [ \"\$(rd $P6/scaling_max_freq)\" = 4608000 ]"' "$(rd $P0/scaling_max_freq)"
sleep 0.8
check "按住期间保持放开" '[ "$(rd $P0/scaling_max_freq)" = 3628800 ]' "$(rd $P0/scaling_max_freq)"
touch_up
check "抬手 + hold 后收紧" 'wait_eval 3 "[ \"\$(rd $P0/scaling_max_freq)\" = 2611200 ]"' "$(rd $P0/scaling_max_freq)"

echo "== 5. 温控读回语义（核心修复）=="
echo 1900800 > "$P0/scaling_max_freq"     # 模拟温控把有效上限压低（读回 < 模块请求）
fg_set 1111 4242
wait_eval 4 '[ "$(get profile)" = game ]'
check "读回值被温控改变后，进游戏仍释放模块上限" '[ "$(rd $P0/scaling_max_freq)" = 3628800 ]' "$(rd $P0/scaling_max_freq)"

echo "== 6. 漂移：有人抬高上限 → 重新施加 =="
fg_set 1111 5555
wait_eval 7 '[ "$(get profile)" = daily ]'
wait_eval 3 '[ "$(rd $P0/scaling_max_freq)" = 2611200 ]'
echo 3628800 > "$P0/scaling_max_freq"
check "≤12s 内重设上限" 'wait_eval 12 "[ \"\$(rd $P0/scaling_max_freq)\" = 2611200 ]"' "$(rd $P0/scaling_max_freq)"

echo "== 7. socket 命令 =="
out=$("$BIN" mode battery)
check "mode battery 立即生效" 'echo "$out" | grep -q "applied=battery" && [ "$(rd $P0/scaling_max_freq)" = 1555200 ] && [ "$(rd $P6/scaling_max_freq)" = 1900800 ]' "$out $(rd $P0/scaling_max_freq)/$(rd $P6/scaling_max_freq)"
"$BIN" mode auto >/dev/null
out=$("$BIN" set intensity 80)
check "intensity 80 → 日常空闲 60%" 'grep -qx "intensity=80" "$DATA/config.ini" && wait_eval 2 "[ \"\$(rd $P0/scaling_max_freq)\" = 1900800 ]"' "$out $(rd $P0/scaling_max_freq)"
"$BIN" set intensity 50 >/dev/null
out=$("$BIN" set mode custom)
check "socket 同样拒绝非法取值" 'echo "$out" | grep -q "^err="' "$out"

echo "== 8. 厂商输入加速（只动静态节点）=="
"$BIN" set kill_boost 1 >/dev/null
check "kill_boost=1 关闭 WALT/oplus 触控加速" 'wait_eval 2 "[ \"\$(rd $FAKE/proc/sys/walt/input_boost_ms)\" = 0 ]" && [ "$(rd $FAKE/proc/sys/walt/sched_boost_on_input)" = 0 ] && [ "$(rd $FAKE/sys/devices/platform/soc/oplus-touch-boost/touch_boost/touch_boost_ms)" = 0 ]' ""
check "瞬态 sched_boost 从不被修改" '[ "$(rd $FAKE/proc/sys/walt/sched_boost)" = 1 ] && ! grep -q "walt/sched_boost <-" "$DATA/wr.trace"' ""
"$BIN" set kill_boost 0 >/dev/null
check "kill_boost=0 逐节点还原原值" 'wait_eval 2 "[ \"\$(rd $FAKE/proc/sys/walt/input_boost_ms)\" = 40 ]" && [ "$(rd $FAKE/proc/sys/walt/sched_boost_on_input)" = 1 ] && [ "$(rd $FAKE/sys/devices/platform/soc/oplus-touch-boost/touch_boost/touch_boost_ms)" = 300 ]' ""

echo "== 9. 激进档（实验）进出 =="
"$BIN" set game_mode aggressive >/dev/null
fg_set 1111 4242
wait_eval 4 '[ "$(get profile)" = game ]'
check "地板 42%→1555200" 'wait_eval 2 "[ \"\$(rd $P0/scaling_min_freq)\" = 1555200 ]"' "$(rd $P0/scaling_min_freq)"
check "UnityMain → prefer_cpu 0x80" 'wait_eval 3 "grep -q \"prefer_cpu <- 4301 0x80\" \"$DATA/wr.trace\""' "$(grep prefer_ "$DATA/wr.trace" | head -3)"
check "frame_per_sec 设为面板 165" '[ "$(rd $FAKE/proc/sys/hmbird_II/frame_per_sec)" = 165 ]' "$(rd $FAKE/proc/sys/hmbird_II/frame_per_sec)"
"$BIN" set game_mode official >/dev/null
check "回到 official：地板释放到 cpuinfo_min" 'wait_eval 2 "[ \"\$(rd $P0/scaling_min_freq)\" = 384000 ]"' "$(rd $P0/scaling_min_freq)"
check "线程属性被清除（<tid> 0）" 'grep -q "prefer_cpu <- 4301 0$" "$DATA/wr.trace"' ""
check "hmbird 参数按写入格式还原" '[ "$(rd $FAKE/proc/sys/hmbird_II/frame_per_sec)" = 120 ]' "$(rd $FAKE/proc/sys/hmbird_II/frame_per_sec)"

echo "== 10. 熄屏 / 电源键 =="
echo 0 > "$FAKE/sys/class/backlight/panel0-backlight/brightness"
wait_eval 7 '[ "$(get profile)" = sleep ]'
check "熄屏 → sleep" '[ "$(get profile)" = sleep ]' "$(get reason)"
check "sleep 只裁高频段 perf 60%/prime 50%" 'wait_eval 2 "[ \"\$(rd $P0/scaling_max_freq)\" = 1900800 ] && [ \"\$(rd $P6/scaling_max_freq)\" = 2246400 ]"' "$(rd $P0/scaling_max_freq)/$(rd $P6/scaling_max_freq)"
echo 120 > "$FAKE/sys/class/backlight/panel0-backlight/brightness"; power_key
check "电源键 → 1 秒内退出 sleep" 'wait_eval 1 "[ \"\$(get profile)\" != sleep ]"' "$(get profile)"

echo "== 11. 崩溃回放（还原日志）=="
fg_set 1111 5555
wait_eval 7 '[ "$(get profile)" = daily ] && [ "$(rd $CG/background/cpu.uclamp.max)" = 30.00 ]'
kill -9 "$DPID"; wait "$DPID" 2>/dev/null
check "被强杀后修改仍在、日志在盘" '[ "$(rd $CG/background/cpu.uclamp.max)" = 30.00 ] && [ -s "$DATA/.restore.journal" ]' ""
"$BIN" run & DPID=$!
wait_eval 8 '[ "$(get profile)" = daily ]'
check "新进程先回放旧日志再接管" 'grep -q "| \`journal\` |.*回放" "$DATA/feather.md" && grep -q "max_freq\\|uclamp" "$DATA/.restore.journal"' "$(grep journal "$DATA/feather.md" | tail -2)"
check "回放后原值不被污染（日志仍记 max）" 'grep -q "background/cpu.uclamp.max	max" "$DATA/.restore.journal"' "$(grep background "$DATA/.restore.journal")"
kill -9 "$DPID"; wait "$DPID" 2>/dev/null
out=$("$BIN" journal-restore)
check "journal-restore 离线回放" 'echo "$out" | grep -q "^restored=[1-9]" && [ "$(rd $CG/background/cpu.uclamp.max)" = max ] && [ "$(rd $P0/scaling_max_freq)" = 3628800 ] && [ ! -e "$DATA/.restore.journal" ]' "$out"
printf '#feather-journal v1 boot=deadbeef\n%s\t%s\n' "$CG/foreground/cpu.uclamp.max" "12.00" > "$DATA/.restore.journal"
out=$("$BIN" journal-restore)
check "上一次开机的日志被丢弃不回放" 'echo "$out" | grep -q "^restored=0" && [ "$(rd $CG/foreground/cpu.uclamp.max)" = max ]' "$out $(rd $CG/foreground/cpu.uclamp.max)"
"$BIN" run & DPID=$!
wait_eval 8 '[ "$(get profile)" = daily ]'

echo "== 12. 纯调度与去 ADPF 边界（零充电/ADPF 写接口）=="
PS="$FAKE/sys/class/power_supply/battery"
out=$("$BIN" set charge_ctrl 1)
check "charge_ctrl 配置键已移除并拒绝" 'echo "$out" | grep -q "err=unknown_key"' "$out"
out=$("$BIN" set cvchg_enable 1)
check "cvchg_enable 配置键已移除并拒绝" 'echo "$out" | grep -q "err=unknown_key"' "$out"
out=$("$BIN" charge)
check "charge 命令已移除" 'echo "$out" | grep -q "err=unknown_cmd"' "$out"
out=$("$BIN" set adpf_enable 1)
check "adpf_enable 配置键已移除并拒绝" 'echo "$out" | grep -q "err=unknown_key"' "$out"
out=$("$BIN" set prop_sf_adpf 1)
check "prop_sf_adpf 配置键已移除并拒绝" 'echo "$out" | grep -q "err=unknown_key"' "$out"
out=$("$BIN" set game_mode adpf)
check "game_mode=adpf 已移除并拒绝" 'echo "$out" | grep -q "err=bad_value"' "$out"
out=$("$BIN" adpf)
check "adpf 命令已移除" 'echo "$out" | grep -q "err=unknown_cmd"' "$out"
out=$("$BIN" scx)
check "scx 诊断命令可用" 'echo "$out" | grep -q "^scx "' "$out"
check "电池限流节点零写入" '[ "$(rd $PS/constant_charge_current_max)" = 6000000 ] && [ "$(rd $PS/input_suspend)" = 0 ]' "$(rd $PS/constant_charge_current_max)/$(rd $PS/input_suspend)"

echo "== 13. 零网络端口与 Markdown 可视化日志 =="
check "不生成 webui.token（已移除网络端口）" '[ ! -e "$DATA/webui.token" ]' ""
check "生成结构化 feather.md 日志" '[ -s "$DATA/feather.md" ] && grep -q "^# 羽量调校" "$DATA/feather.md" && grep -q "^| 时间 | 级别 | 模块 | 事件详情 |$" "$DATA/feather.md"' "$(head -8 "$DATA/feather.md" 2>/dev/null)"
log_out=$("$BIN" log 10)
check "CLI log 返回合法 Markdown 表格" 'echo "$log_out" | grep -q "^## 会话启动" && echo "$log_out" | grep -q "^| 时间 | 级别 | 模块 | 事件详情 |$"' "$(echo "$log_out" | head -6)"
out=$("$BIN" pkg add com.sock.test)
check "socket pkg add 落盘" 'grep -qx "com.sock.test" "$DATA/games.conf"' "$out"
out=$("$BIN" pkg del com.sock.test)
check "socket pkg del 落盘" '! grep -qx "com.sock.test" "$DATA/games.conf"' "$out"

echo "== 14. 图标抠取与注入防护 =="
IA="$DATA/apks"; mkdir -p "$IA/w/res/mipmap-xxxhdpi-v4" "$IA/w/res/mipmap-xxhdpi-v4" "$IA/evil/res/drawable"
mkpng(){ printf '\211PNG\r\n\032\n\000\000\000\015IHDR\000\000\000\300\000\000\000\300' > "$1"; head -c "$2" /dev/zero >> "$1"; }
mkpng "$IA/w/res/mipmap-xxxhdpi-v4/ic_launcher.png" 200
mkpng "$IA/w/res/mipmap-xxhdpi-v4/ic_launcher_foreground.png" 900
(cd "$IA/w" && zip -qr ../w.apk .)
mkpng "$IA/evil/res/drawable/icon\$(touch \$HOME_PWN).png" 200
mkpng "$IA/evil/res/drawable/ic_launcher;touch PWNED2.png" 200
(cd "$IA/evil" && zip -qr ../evil.apk . 2>/dev/null)
cat > "$T/fakebin/pm" <<EOF
#!/bin/sh
case "\$2" in
  com.fake.w) echo "package:$IA/w.apk" ;;
  com.fake.evil) echo "package:$IA/evil.apk" ;;
esac
EOF
chmod +x "$T/fakebin/pm"
if command -v unzip >/dev/null 2>&1; then
  out=$("$BIN" icon com.fake.w)
  check "选中 ic_launcher（跳过前景层）" 'echo "$out" | grep -q "^ok=" && [ "$(stat -c %s "$DATA/icons/com.fake.w")" = 224 ]' "$out"
  export HOME_PWN="$T/PWNED"
  out=$(cd "$T" && "$BIN" icon com.fake.evil)
  check "恶意资源名不被执行" '[ ! -e "$T/PWNED" ] && [ ! -e "$T/PWNED2" ] && [ ! -e "$DATA/PWNED2" ]' "$out"
  out=$("$BIN" icon '../../etc/passwd')
  check "非法包名直接拒绝" 'echo "$out" | grep -q "err=no_icon"' "$out"
else
  echo "  (skip) 未安装 unzip"
fi

echo "== 15. 停止标记 → 还原并退出 =="
fg_set 1111 5555
wait_eval 4 '[ "$(get profile)" = daily ]'
touch "$MOD/disable"
check "≤3s 内退出" 'wait_eval 3 "! kill -0 $DPID 2>/dev/null"' ""
wait "$DPID" 2>/dev/null
check "上限/uclamp 全部还原" '[ "$(rd $P0/scaling_max_freq)" = 3628800 ] && [ "$(rd $P6/scaling_max_freq)" = 4608000 ] && [ "$(rd $CG/background/cpu.uclamp.max)" = max ] && [ "$(rd $CG/foreground/cpu.uclamp.max)" = max ]' ""
check "还原日志清空、state=stopped" '[ ! -e "$DATA/.restore.journal" ] && grep -qx "profile=stopped" "$DATA/state"' "$(grep profile= "$DATA/state")"
rm -f "$MOD/disable"
exec 7>&- 8>&-

echo
echo "--------------------------------------------"
printf "结果: \033[32m%d passed\033[0m, \033[31m%d failed\033[0m\n" "$PASS" "$FAIL"
if [ "$FAIL" -eq 0 ]; then rm -rf "$T"; exit 0; fi
echo "---- log ----"; tail -40 "$DATA/feather.md"
echo "Failed test data preserved: $T"
exit 1
