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
ui_print "- 羽量调校 FeatherTune v3.3.2"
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
[ -f "$MODPATH/bin/cvchg.ko" ] && chmod 0644 "$MODPATH/bin/cvchg.ko" 2>/dev/null
V=$(FEATHER_DATA="$MODPATH/.version-check" FEATHER_MODDIR="$MODPATH" "$MODPATH/bin/feather" version 2>/dev/null)
RC=$?
rm -rf "$MODPATH/.version-check" 2>/dev/null
[ "$RC" = "0" ] && [ -n "$V" ] || abort "守护进程自检失败，不安装"
ui_print "- 守护进程可执行: $V"
for f in config.ini games.conf rules.conf corealloc.conf apps.conf labels.conf; do
  [ -f "$MODPATH/etc/$f" ] || abort "安装包缺少默认配置: $f"
done

mkdir -p "$DATA" 2>/dev/null || abort "无法创建用户数据目录"
sh "$MODPATH/service.sh" stop || abort "旧进程未停止，保留现有配置并中止升级"
for f in config.ini games.conf rules.conf corealloc.conf apps.conf labels.conf; do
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
# v2.0/v2.1 → v3.2 无损补全多协议恒压闭环缺失配置键（逐键校验，保留用户已有值）
if [ -f "$CONF" ]; then
  cv_missing=""
  for kv in \
    cvchg_enable=0 cvchg_thermal_target=450 cvchg_max_temp=500 cvchg_resume_temp=480 \
    cvchg_setpoint=0 cvchg_pps_setpoint=0 cvchg_cap_max=0 cvchg_pps_cap_max=5000 \
    cvchg_derate_floor=910 cvchg_kmod_enable=1 cvchg_ladder_hook=1 cvchg_full_hook=0 \
    cvchg_warm_hook=1 cvchg_pdo_hook=1 cvchg_timer_reset=1 cvchg_peak_boost=0 cvchg_ufcs_enable=1 \
    cvchg_vooc_enable=1 cvchg_pps_enable=1 cvchg_bypass_buck=0 \
    cvchg_shell_inject=0 cvchg_shell_val=360
  do
    k=${kv%%=*}
    has_key "$k" || cv_missing="${cv_missing}${kv}
"
  done
  if [ -n "$cv_missing" ]; then
    {
      echo ""
      echo "# --- 多协议恒压充电加速与速度型 PI 温控闭环（自动补全缺失项）---"
      printf '%s' "$cv_missing"
    } >> "$CONF"
    ui_print "- 已无损补全多协议恒压控充配置项"
  fi
fi
# v2.x → v3.0 无损补全 ADPF 主调度配置段（保留用户已有键值，升级前备份）
if [ -f "$CONF" ] && ! has_key adpf_enable; then
  [ -e "$DATA/config.ini.v2.bak" ] || cp "$CONF" "$DATA/config.ini.v2.bak" 2>/dev/null
  {
    echo ""
    echo "# --- v3.0 新增：Google ADPF 范式主调度闭环（默认开启）---"
    echo "adpf_enable=1"
    has_key adpf_target_fps || echo "adpf_target_fps=0"
    has_key adpf_uclamp_min_max || echo "adpf_uclamp_min_max=640"
    has_key adpf_worker_max || echo "adpf_worker_max=512"
    has_key adpf_boost_load_up || echo "adpf_boost_load_up=320"
    has_key adpf_boost_launch || echo "adpf_boost_launch=512"
    has_key adpf_sf_enable || echo "adpf_sf_enable=1"
    has_key adpf_thermal_headroom || echo "adpf_thermal_headroom=1"
  } >> "$CONF"
  ui_print "- 已补全 v3.0 ADPF 主调度闭环配置段（备份: config.ini.v2.bak）"
fi
# v3.0/v3.1.x → v3.1.3+ 无损补全纯内存一次性属性配置段（默认全关，保留用户已有键值）
if [ -f "$CONF" ]; then
  prop_missing=""
  for kv in prop_sf_adpf=0 prop_hwui_hint=0 prop_adreno_no_aff=0; do
    k=${kv%%=*}
    has_key "$k" || prop_missing="${prop_missing}${kv}
"
  done
  if [ -n "$prop_missing" ]; then
    {
      echo ""
      echo "# --- 纯内存一次性渲染/原生 ADPF 属性（默认全关，还原/卸载自动清零）---"
      printf '%s' "$prop_missing"
    } >> "$CONF"
    ui_print "- 已补全纯内存一次性属性配置段（默认全关）"
  fi
fi
# v3.2 → v3.3 无损补全核心分配双引擎与 OPLUS 内核协同配置键（默认关闭，保留用户已有键值）
if [ -f "$CONF" ]; then
  ca_missing=""
  for kv in core_alloc=0 core_alloc_cpuset=1 core_alloc_game_yield=1 core_alloc_skip_self=0 bouncing_guard=0 game_opt_unlimit=0; do
    k=${kv%%=*}
    has_key "$k" || ca_missing="${ca_missing}${kv}
"
  done
  if [ -n "$ca_missing" ]; then
    {
      echo ""
      echo "# --- v3.3 新增：核心分配双引擎与 OPLUS 内核按场景协同（默认关闭，规则见 corealloc.conf）---"
      printf '%s' "$ca_missing"
    } >> "$CONF"
    ui_print "- 已补全 v3.3 核心分配与内核协同配置项（默认关闭）"
  fi
fi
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
[ -e "$DATA/feather.log" ] || touch "$DATA/feather.log" 2>/dev/null
ui_print "- 安装完成，重启后生效；也可运行 bin/ctl.sh start"
ui_print "- KernelSU/APatch: WebUI；Magisk: 操作按钮打开浏览器界面"
# 不 exit：交还安装器完成清理
