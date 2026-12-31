#!/bin/bash
# ============================================================================
#  FeatherTune v6.0 端到端回归：Linux/WSL 真二进制 + 假文件树
#    bash tests/run_tests_wsl.sh
#    FEATHER_TEST_BIN=/path/feather bash tests/run_tests_wsl.sh
#  覆盖：拓扑/掩码、零硬限频边界(零 scaling_max/min_freq 写入)、中枢动态分档、
#        前台识别、场景迟滞、触控/启动窗口、Scene 风格核心分配、熄屏/电源键、
#        崩溃回放、纯 UNIX socket(零 TCP 端口)、Markdown 可视化日志、停止标记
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
mkdir -p "$DATA" "$MOD/etc" "$T/fakebin"
cp "$PROJ"/module/etc/*.conf "$PROJ/module/etc/config.ini" "$DATA/"
cp "$PROJ"/module/etc/*.conf "$PROJ/module/etc/config.ini" "$MOD/etc/"
echo "com.test.game" >> "$DATA/games.conf"
sed -i 's/^log_level=.*/log_level=2/; s/^boost_ms=.*/boost_ms=800/; s/^touch_hold_ms=.*/touch_hold_ms=500/' "$DATA/config.ini"
for t in dumpsys settings getprop; do printf '#!/bin/sh\nexit 0\n' > "$T/fakebin/$t"; chmod +x "$T/fakebin/$t"; done
export FEATHER_DATA="$DATA" FEATHER_MODDIR="$MOD"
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
out=$("$BIN" set intensity 55)
check "离线 set 只写配置不碰硬件" 'echo "$out" | grep -q "daemon=down" && grep -qx "intensity=55" "$DATA/config.ini" && [ "$(rd $P0/scaling_max_freq)" = 3628800 ]' "$out"
"$BIN" set intensity 50 >/dev/null
out=$("$BIN" set evil_key 1); rc=$?
check "未知配置键被拒绝" '[ "$rc" != 0 ] && echo "$out" | grep -q "err=unknown_key"' "$out rc=$rc"
out=$("$BIN" set intensity 999)
check "越界取值被拒绝" 'echo "$out" | grep -q "err=bad_value" && grep -qx "intensity=50" "$DATA/config.ini"' "$out"

echo "== 2. 启动：前台游戏 =="
exec 7<>"$FAKE/dev/input/event0" 8<>"$FAKE/dev/input/event1"
"$BIN" run & DPID=$!
wait_eval 8 '[ "$(get profile)" = game ]'
out=$(S)
check "profile=game 且声明零硬限频" 'echo "$out" | grep -qx "profile=game" && echo "$out" | grep -qx "no_hard_clamp=1"' "$(echo "$out" | grep -E '^(profile|no_hard_clamp)=')"
check "绕过 systemui(adj<0) 选中游戏" 'echo "$out" | grep -qx "fg=com.test.game" && echo "$out" | grep -qx "fg_source=1"' "$(echo "$out" | grep -E '^fg')"
check "official 不碰 uclamp/scaling_max_freq/hmbird" '[ "$(rd $CG/background/cpu.uclamp.max)" = max ] && [ "$(rd $P0/scaling_max_freq)" = 3628800 ] && [ "$(rd $FAKE/proc/sys/hmbird_II/frame_per_sec)" = 120 ]' ""
check "inotify / 触摸 / 电源键就绪" 'echo "$out" | grep -qx "inotify=1" && echo "$out" | grep -qx "touch_dev=1" && echo "$out" | grep -qx "key_dev=1"' ""
check "控制 socket 0600" '[ -S "$DATA/control.sock" ] && [ "$(stat -c %a "$DATA/control.sock")" = 600 ]' ""

echo "== 3. 切到普通应用 → 日常（零硬限频 + 中枢动态分档） =="
fg_set 1111 5555
wait_eval 7 '[ "$(get profile)" = daily ]'
check "profile=daily" '[ "$(get profile)" = daily ]' "$(get reason)"
check "日常绝不写入 scaling_max_freq / scaling_min_freq" '[ "$(rd $P0/scaling_max_freq)" = 3628800 ] && [ "$(rd $P6/scaling_max_freq)" = 4608000 ] && [ "$(rd $P0/scaling_min_freq)" = 384000 ]' "$(rd $P0/scaling_max_freq)/$(rd $P6/scaling_max_freq)"
check "uclamp bg/sys-bg/fg = 30/40/60，top-app 不动" '[ "$(rd $CG/background/cpu.uclamp.max)" = 30.00 ] && [ "$(rd $CG/system-background/cpu.uclamp.max)" = 40.00 ] && [ "$(rd $CG/foreground/cpu.uclamp.max)" = 60.00 ] && [ "$(rd $CG/top-app/cpu.uclamp.max)" = max ]' ""
check "还原日志已持久化（uclamp）" 'grep -q "^#feather-journal v1 boot=" "$DATA/.restore.journal" && grep -q "uclamp.max" "$DATA/.restore.journal"' ""
mkdir -p "$FAKE/proc/6666/task/6666"; echo com.test.other > "$FAKE/proc/6666/cmdline"; echo 0 > "$FAKE/proc/6666/oom_score_adj"
fg_set 1111 6666
check "切换应用 → 中枢 0ms 切入 T3_BURST（inotify）" 'wait_eval 1 "[ \"\$(get hub_tier)\" = T3_BURST ]"' "$(get hub_tier)"
check "启动窗口到期 + 防抖后平滑回落" 'wait_eval 5 "[ \"\$(get hub_tier)\" != T3_BURST ]"' "$(get hub_tier)"

echo "== 4. 触控感知（中枢 0ms 升档，零硬限频） =="
touch_down
check "按下 → 中枢切入 T2_BALANCED (interactive=1)" 'wait_eval 1 "[ \"\$(get interactive)\" = 1 ] && [ \"\$(get hub_tier)\" = T2_BALANCED ]"' "$(get hub_tier)/$(get interactive)"
touch_up
check "抬手后 interactive 归 0 且不写 scaling_max_freq" 'wait_eval 2 "[ \"\$(get interactive)\" = 0 ] && [ \"\$(rd $P0/scaling_max_freq)\" = 3628800 ]"' "$(get interactive)"

echo "== 5. socket 命令与中枢遥测 =="
out=$("$BIN" hub)
check "hub 命令输出中枢遥测" 'echo "$out" | grep -q "^hub no_hard_clamp=1"' "$out"
out=$("$BIN" mode battery)
check "mode battery 立即生效（不写 scaling_max_freq）" 'echo "$out" | grep -q "applied=battery" && [ "$(rd $CG/background/cpu.uclamp.max)" = 20.00 ] && [ "$(rd $P0/scaling_max_freq)" = 3628800 ]' "$out"
"$BIN" mode auto >/dev/null
out=$("$BIN" set mode custom)
check "socket 同样拒绝非法取值" 'echo "$out" | grep -q "^err="' "$out"

echo "== 6. Scene 风格 CPU 核心分配（全局 4 分组 + 还原） =="
"$BIN" set core_alloc 1 >/dev/null
check "开启 core_alloc 后应用全局 4 组 cpuset" 'wait_eval 2 "[ \"\$(rd $CG/background/cpuset.cpus)\" = 0-3 ] && [ \"\$(rd $CG/foreground/cpuset.cpus)\" = 0-5 ]"' "$(rd $CG/background/cpuset.cpus)/$(rd $CG/foreground/cpuset.cpus)"
"$BIN" corealloc preset perf >/dev/null
check "Scene 一键方案 perf 收紧后台至 0-1" 'wait_eval 2 "[ \"\$(rd $CG/background/cpuset.cpus)\" = 0-1 ]"' "$(rd $CG/background/cpuset.cpus)"
"$BIN" set core_alloc 0 >/dev/null
check "关闭 core_alloc 原子还原全部 cpuset" 'wait_eval 2 "[ \"\$(rd $CG/background/cpuset.cpus)\" = 0-7 ] && [ \"\$(rd $CG/foreground/cpuset.cpus)\" = 0-7 ]"' "$(rd $CG/background/cpuset.cpus)"

echo "== 7. 熄屏 / 电源键 =="
echo 0 > "$FAKE/sys/class/backlight/panel0-backlight/brightness"
wait_eval 7 '[ "$(get profile)" = sleep ]'
check "熄屏 → sleep 且超大核软目标归 0（不写 scaling_max_freq）" '[ "$(get profile)" = sleep ] && [ "$(get cap_prime_pct)" = 0 ] && [ "$(rd $P6/scaling_max_freq)" = 4608000 ]' "$(get profile)/$(get cap_prime_pct)"
echo 120 > "$FAKE/sys/class/backlight/panel0-backlight/brightness"; power_key
check "电源键 → 1 秒内退出 sleep" 'wait_eval 1 "[ \"\$(get profile)\" != sleep ]"' "$(get profile)"

echo "== 8. 崩溃回放（还原日志） =="
fg_set 1111 5555
wait_eval 7 '[ "$(get profile)" = daily ] && [ "$(rd $CG/background/cpu.uclamp.max)" = 30.00 ]'
kill -9 "$DPID"; wait "$DPID" 2>/dev/null
check "被强杀后修改仍在、日志在盘" '[ "$(rd $CG/background/cpu.uclamp.max)" = 30.00 ] && [ -s "$DATA/.restore.journal" ]' ""
"$BIN" run & DPID=$!
wait_eval 8 '[ "$(get profile)" = daily ]'
check "新进程先回放旧日志再接管" 'grep -q "| \`journal\` |.*回放" "$DATA/feather.md" && grep -q "uclamp" "$DATA/.restore.journal"' "$(grep journal "$DATA/feather.md" | tail -2)"
check "回放后原值不被污染（日志仍记 max）" 'grep -q "background/cpu.uclamp.max	max" "$DATA/.restore.journal"' "$(grep background "$DATA/.restore.journal")"
kill -9 "$DPID"; wait "$DPID" 2>/dev/null
out=$("$BIN" journal-restore)
check "journal-restore 离线回放" 'echo "$out" | grep -q "^restored=[1-9]" && [ "$(rd $CG/background/cpu.uclamp.max)" = max ] && [ ! -e "$DATA/.restore.journal" ]' "$out"
"$BIN" run & DPID=$!
wait_eval 8 '[ "$(get profile)" = daily ]'

echo "== 9. 硬边界：零硬限频 / 零线程分配 / 零充电 / 零 ADPF / 零多余功能 =="
check "全程 wr.trace 零 scaling_max_freq / scaling_min_freq 写入" '! grep -Eq "scaling_(max|min)_freq <-" "$DATA/wr.trace"' "$(grep -E 'scaling_(max|min)_freq' "$DATA/wr.trace" | head -3)"
for k in game_min_pct thread_opt kill_boost io_tune hmbird_tune prop_adreno_no_aff bouncing_guard game_opt_unlimit core_alloc_skip_self charge_ctrl cvchg_enable adpf_enable; do
  out=$("$BIN" set "$k" 1)
  check "废弃配置键 $k 已移除并拒绝" 'echo "$out" | grep -q "err=unknown_key"' "$out"
done
for gm in adpf light aggressive; do
  out=$("$BIN" set game_mode "$gm")
  check "废弃 game_mode=$gm 已移除并拒绝" 'echo "$out" | grep -q "err=bad_value"' "$out"
done
for c in charge adpf rules boost icon; do
  out=$("$BIN" "$c")
  check "废弃命令 $c 已移除" 'echo "$out" | grep -q "err=unknown_cmd"' "$out"
done

echo "== 10. 零网络端口与 Markdown 可视化日志 =="
check "不生成 webui.token（已移除网络端口）" '[ ! -e "$DATA/webui.token" ]' ""
check "生成结构化 feather.md 日志" '[ -s "$DATA/feather.md" ] && grep -q "^# 羽量调校" "$DATA/feather.md" && grep -q "^| 时间 | 级别 | 模块 | 事件详情 |$" "$DATA/feather.md"' ""
log_out=$("$BIN" log 10)
check "CLI log 返回合法 Markdown 表格" 'echo "$log_out" | grep -q "^## 会话启动" && echo "$log_out" | grep -q "^| 时间 | 级别 | 模块 | 事件详情 |$"' ""
out=$("$BIN" pkg add com.sock.test)
check "socket pkg add 落盘" 'grep -qx "com.sock.test" "$DATA/games.conf"' "$out"
out=$("$BIN" pkg del com.sock.test)
check "socket pkg del 落盘" '! grep -qx "com.sock.test" "$DATA/games.conf"' "$out"

echo "== 11. 停止标记 → 还原并退出 =="
touch "$MOD/disable"
check "≤3s 内退出" 'wait_eval 3 "! kill -0 $DPID 2>/dev/null"' ""
wait "$DPID" 2>/dev/null
check "uclamp 全部还原、日志清空、state=stopped" '[ "$(rd $CG/background/cpu.uclamp.max)" = max ] && [ "$(rd $CG/foreground/cpu.uclamp.max)" = max ] && [ ! -e "$DATA/.restore.journal" ] && grep -qx "profile=stopped" "$DATA/state"' ""
rm -f "$MOD/disable"
exec 7>&- 8>&-

echo
echo "--------------------------------------------"
printf "结果: \033[32m%d passed\033[0m, \033[31m%d failed\033[0m\n" "$PASS" "$FAIL"
if [ "$FAIL" -eq 0 ]; then rm -rf "$T"; exit 0; fi
echo "---- log ----"; tail -40 "$DATA/feather.md"
echo "Failed test data preserved: $T"
exit 1
