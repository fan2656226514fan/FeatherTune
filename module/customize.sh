#!/system/bin/sh
# 由管理器安装器 source 执行：结束时 return，不能 exit 调用方。
SKIPUNZIP=0
DATA=/data/adb/feather

command -v ui_print >/dev/null 2>&1 || ui_print() { echo "$1"; }
if ! command -v abort >/dev/null 2>&1; then
  ui_print "! 缺少管理器 abort 函数，请从受支持的 ROOT 管理器安装"
  return 1
fi
[ -n "${MODPATH:-}" ] || abort "MODPATH 为空，安装环境异常"
ui_print "- 羽量调校 FeatherTune v2.1.0"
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

mkdir -p "$DATA" 2>/dev/null || abort "无法创建用户数据目录"
sh "$MODPATH/service.sh" stop || abort "旧进程未停止，保留现有配置并中止升级"
for f in config.ini games.conf rules.conf apps.conf labels.conf; do
  if [ ! -e "$DATA/$f" ]; then
    [ -f "$MODPATH/etc/$f" ] || abort "安装包缺少默认配置: $f"
    cp "$MODPATH/etc/$f" "$DATA/$f" || abort "无法初始化配置: $f"
    ui_print "- 初始化配置: $f"
  fi
done

# v1.x → v2.0 配置迁移（只在旧配置上执行一次，先备份）
CONF="$DATA/config.ini"
if [ -f "$CONF" ] && ! grep -q '^touch_aware=' "$CONF"; then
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
    echo "touch_hold_ms=1500"
  } >> "$CONF"
  ui_print "- 已迁移 v1.x 配置（备份: config.ini.v1.bak）"
  ui_print "  · 移除充电温度伪装与游戏 cpuset 收窄"
  ui_print "  · 恢复厂商触控加速，新增触控感知上限"
fi
# 合并新版游戏名单（只追加缺失的包名，不删除用户条目）
if [ -f "$DATA/games.conf" ] && [ -f "$MODPATH/etc/games.conf" ]; then
  added=0
  while IFS= read -r line || [ -n "$line" ]; do
    case "$line" in ''|'#'*) continue ;; esac
    grep -qxF "$line" "$DATA/games.conf" || { echo "$line" >> "$DATA/games.conf"; added=$((added + 1)); }
  done < "$MODPATH/etc/games.conf"
  [ "$added" -gt 0 ] && ui_print "- 游戏名单新增 $added 个包名"
fi
[ -e "$DATA/feather.log" ] || touch "$DATA/feather.log" 2>/dev/null
ui_print "- 安装完成，重启后生效；也可运行 bin/ctl.sh start"
ui_print "- KernelSU/APatch: WebUI；Magisk: 操作按钮打开浏览器界面"
# 不 exit：交还安装器完成清理
