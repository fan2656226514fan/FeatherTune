#!/system/bin/sh
# 由管理器安装器 source 执行：结束时 return，不能 exit 调用方。
SKIPUNZIP=0
DATA=/data/adb/feather

command -v ui_print >/dev/null 2>&1 || ui_print() { echo "$1"; }
if ! command -v abort >/dev/null 2>&1; then
  ui_print "! 缺少管理器 abort 函数，请从受支持的 ROOT 管理器安装"
  return 1 2>/dev/null || exit 1
fi
[ -n "${MODPATH:-}" ] || abort "MODPATH 为空，安装环境异常"
ui_print "- 羽量调校 FeatherTune v6.0.1"
ABI=$(getprop ro.product.cpu.abi 2>/dev/null)
SDK=$(getprop ro.build.version.sdk 2>/dev/null)
[ "$ABI" = "arm64-v8a" ] || abort "仅支持 arm64-v8a；当前 ABI: ${ABI:-unknown}"
case "$SDK" in
  35|36|37) ;;
  *) abort "仅支持 Android SDK 35–37；当前 SDK: ${SDK:-unknown}" ;;
esac

ROOT_ENV=unknown
if [ "${APATCH:-}" = "true" ]; then
  ROOT_ENV="APatch ${APATCH_VER:-unknown}"
elif [ "${KSU:-}" = "true" ]; then
  ROOT_ENV="KernelSU-compatible ${KSU_VER:-unknown}"
elif [ -n "${MAGISK_VER_CODE:-}" ]; then
  ROOT_ENV="Magisk ${MAGISK_VER:-unknown}"
fi
ui_print "- 安装环境: $ROOT_ENV / ABI=$ABI / SDK=$SDK"
ui_print "- 无需 system 挂载；可与元模块共存"

[ -f "$MODPATH/bin/feather" ] || abort "安装包缺少守护进程 bin/feather"
chmod 0755 "$MODPATH/bin/feather" "$MODPATH"/*.sh "$MODPATH"/bin/*.sh 2>/dev/null || abort "无法设置可执行权限"
[ -f "$MODPATH/bin/scx_feather" ] && chmod 0755 "$MODPATH/bin/scx_feather" 2>/dev/null
V=$(FEATHER_DATA="$MODPATH/.version-check" FEATHER_MODDIR="$MODPATH" "$MODPATH/bin/feather" version 2>/dev/null)
RC=$?
rm -rf "$MODPATH/.version-check" 2>/dev/null
[ "$RC" = "0" ] && [ -n "$V" ] || abort "守护进程自检失败，不安装"
ui_print "- 守护进程可执行: $V"
for f in config.ini games.conf corealloc.conf apps.conf labels.conf; do
  [ -f "$MODPATH/etc/$f" ] || abort "安装包缺少默认配置: $f"
done

mkdir -p "$DATA" 2>/dev/null || abort "无法创建用户数据目录"
sh "$MODPATH/service.sh" stop || abort "旧进程未停止，保留现有配置并中止升级"
for f in config.ini games.conf corealloc.conf apps.conf labels.conf; do
  if [ ! -e "$DATA/$f" ]; then
    cp "$MODPATH/etc/$f" "$DATA/$f" || abort "无法初始化配置: $f"
    ui_print "- 初始化配置: $f"
  fi
done

has_key() {
  grep -Eq "^[[:space:]]*$1[[:space:]]*=" "$CONF"
}

# v1.x → v2.0 配置迁移（只在旧配置上执行一次，先备份）
CONF="$DATA/config.ini"
if [ -f "$CONF" ] && ! has_key touch_aware; then
  cp "$CONF" "$DATA/config.ini.v1.bak" 2>/dev/null
  # 1) 充电温度伪装已移除（绕过充电温度保护，存在安全风险）
  sed -i 's/^accel_\([a-z_]*\)=/# v2.0 已移除: accel_\1=/' "$CONF"
  # 2) 游戏 cpuset 收窄在风驰（sched_ext）下无效，GPU 项为空操作
  sed -i 's/^game_bg_cpus=/# v2.0 已移除: game_bg_cpus=/; s/^gpu_tune=/# v2.0 已移除: gpu_tune=/' "$CONF"
  # 3) 旧默认关闭厂商触控加速；v2.0 改为保留（上限会同时约束它的功耗）
  sed -i 's/^kill_boost=1[[:space:]]*$/kill_boost=0/' "$CONF"
  {
    echo ""
    echo "# --- v2.0 新增 ---"
    echo "# 触控感知：手指在屏幕上时放开日常上限，离手 touch_hold_ms 毫秒后收紧"
    echo "touch_aware=1"
    has_key touch_hold_ms || echo "touch_hold_ms=1500"
  } >> "$CONF"
  ui_print "- 已迁移 v1.x 配置（备份: config.ini.v1.bak）"
  ui_print "  · 移除充电温度伪装与游戏 cpuset 收窄"
  ui_print "  · 恢复厂商触控加速，新增触控感知上限"
fi
# v3.x → v4.0 清理已独立拆分至 OP15Charge 的充电配置键（先备份，保留全部调度配置）
if [ -f "$CONF" ] && grep -Eq '^[[:space:]]*(charge_ctrl|charge_knee_soc|charge_temp_wall|charge_resume_temp|charge_curve|battery_cells|cvchg_[a-z0-9_]+)[[:space:]]*=' "$CONF"; then
  [ -e "$DATA/config.ini.v3.bak" ] || cp "$CONF" "$DATA/config.ini.v3.bak" 2>/dev/null
  sed -i -E 's/^[[:space:]]*((charge_ctrl|charge_knee_soc|charge_temp_wall|charge_resume_temp|charge_curve|battery_cells|cvchg_[a-z0-9_]+)[[:space:]]*=)/# v4.0 已拆分至独立项目 OP15Charge: \1/' "$CONF"
  ui_print "- 已清理 v3.x 充电配置项（充电功能已独立至 OP15Charge，备份: config.ini.v3.bak）"
fi
# v4.x → v5.0 移除旧版 Google ADPF 配置项并补全 sched_ext 主调度配置键（保留用户其余调度配置）
if [ -f "$CONF" ] && grep -Eq '^[[:space:]]*(adpf_[a-z0-9_]+|prop_sf_adpf|prop_hwui_hint)[[:space:]]*=' "$CONF"; then
  [ -e "$DATA/config.ini.v4.bak" ] || cp "$CONF" "$DATA/config.ini.v4.bak" 2>/dev/null
  sed -i -E 's/^[[:space:]]*((adpf_[a-z0-9_]+|prop_sf_adpf|prop_hwui_hint)[[:space:]]*=)/# v5.0 已移除并替换为 sched_ext: \1/' "$CONF"
  sed -i 's/^[[:space:]]*game_mode[[:space:]]*=[[:space:]]*adpf([[:space:]]|#|$)/game_mode=scx\1/' "$CONF" 2>/dev/null || \
    sed -i 's/^game_mode=adpf$/game_mode=scx/' "$CONF"
  ui_print "- 已清理旧版 ADPF 配置项（备份: config.ini.v4.bak）"
fi
if [ -f "$CONF" ]; then
  scx_missing=""
  for kv in scx_enable=1 scx_compaction=1 scx_prime_bias=50 scx_preempt=1 scx_thermal_guard=1 prop_adreno_no_aff=0; do
    k=${kv%%=*}
    has_key "$k" || scx_missing="${scx_missing}${kv}
"
  done
  if [ -n "$scx_missing" ]; then
    {
      echo ""
      echo "# --- v5.0 新增：Linux 6.12 sched_ext 主调度闭环（非 SCX 自动回退 WALT/EAS）---"
      printf '%s' "$scx_missing"
    } >> "$CONF"
    ui_print "- 已补全 v5.0 sched_ext 主调度配置项"
  fi
fi
# v6.0 零硬限频与极简精简迁移：清理废弃硬限频/线程分配/杂项开关并补全中枢键
if [ -f "$CONF" ]; then
  if grep -Eq '^[[:space:]]*(game_min_pct|thread_opt|kill_boost|io_tune|hmbird_tune|hmbird_coeff|hmbird_high_ratio|hmbird_heavy|hmbird_frame_per_sec|prop_adreno_no_aff|bouncing_guard|game_opt_unlimit|core_alloc_cpuset|core_alloc_skip_self)[[:space:]]*=' "$CONF"; then
    sed -i -E 's/^[[:space:]]*((game_min_pct|thread_opt|kill_boost|io_tune|hmbird_tune|hmbird_coeff|hmbird_high_ratio|hmbird_heavy|hmbird_frame_per_sec|prop_adreno_no_aff|bouncing_guard|game_opt_unlimit|core_alloc_cpuset|core_alloc_skip_self)[[:space:]]*=)/# 已精简移除: \1/' "$CONF"
    ui_print "- 已清理废弃硬限频/线程归位/冗余实验配置项"
  fi
  sed -i -E 's/^[[:space:]]*game_mode[[:space:]]*=[[:space:]]*(light|aggressive)([[:space:]]|#|$)/game_mode=official\2/' "$CONF" 2>/dev/null || true
  hub_missing=""
  for kv in hub_dynamic=1 hub_starve_guard=1 core_alloc=0 core_alloc_game_yield=1; do
    k=${kv%%=*}
    has_key "$k" || hub_missing="${hub_missing}${kv}
"
  done
  if [ -n "$hub_missing" ]; then
    {
      echo ""
      echo "# --- 动态调度中枢与 Scene 风格核心分配 ---"
      printf '%s' "$hub_missing"
    } >> "$CONF"
    ui_print "- 已补全中枢与核心分配配置项"
  fi
fi
rm -f "$DATA/rules.conf" "$DATA/.prop.journal" 2>/dev/null
# 合并新版游戏名单（只追加缺失的包名，去 CR 且确保尾部换行，不删除用户条目）
if [ -f "$DATA/games.conf" ] && [ -f "$MODPATH/etc/games.conf" ]; then
  if [ -s "$DATA/games.conf" ] && [ -n "$(tail -c 1 "$DATA/games.conf" 2>/dev/null)" ]; then
    echo "" >> "$DATA/games.conf"
  fi
  added=0
  while IFS= read -r line || [ -n "$line" ]; do
    line=$(printf '%s' "$line" | tr -d '\r')
    case "$line" in ''|'#'*) continue ;; esac
    grep -qxF "$line" "$DATA/games.conf" || { echo "$line" >> "$DATA/games.conf"; added=$((added + 1)); }
  done < "$MODPATH/etc/games.conf"
  [ "$added" -gt 0 ] && ui_print "- 游戏名单新增 $added 个包名"
fi
rm -f "$DATA/webui.token" "$DATA/feather.log" "$DATA/feather.log.1" 2>/dev/null
[ -e "$DATA/feather.md" ] || touch "$DATA/feather.md" 2>/dev/null
rm -f "$DATA/stop" 2>/dev/null
# 自动识别当前系统环境是否存在 NoActive（/data/system/NoActive_????????），存在则备份并释放协同配置
if [ -x "$MODPATH/bin/noactive_sync.sh" ] && [ -f "$MODPATH/etc/noactive_policy.conf" ]; then
  sh "$MODPATH/bin/noactive_sync.sh" --install
fi
ui_print "- 安装完成，重启后生效；也可运行 bin/ctl.sh start"
ui_print "- KernelSU / SukiSU / APatch: 管理器 WebUI（零网络端口）；运行日志: $DATA/feather.md"
# 不 exit：交还安装器完成清理
