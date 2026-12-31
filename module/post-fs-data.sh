#!/system/bin/sh
# 开机阻塞阶段：补全默认配置文件并清理上次遗留的手动停止标记（零分区/属性写入）
MODDIR=$(CDPATH= cd "${0%/*}" 2>/dev/null && pwd -P) || exit 0
DATA=${FEATHER_DATA:-/data/adb/feather}
mkdir -p "$DATA" 2>/dev/null || exit 0
for f in config.ini games.conf corealloc.conf apps.conf labels.conf; do
  [ -e "$DATA/$f" ] || cp "$MODDIR/etc/$f" "$DATA/$f" 2>/dev/null
done
rm -f "$DATA/stop" "$DATA/webui.token" 2>/dev/null
exit 0
