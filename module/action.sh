#!/system/bin/sh
# Open the authenticated browser WebUI; mode changes remain explicit CLI operations.
MODDIR=$(CDPATH= cd "${0%/*}" 2>/dev/null && pwd -P) || exit 1
DATA=${FEATHER_DATA:-/data/adb/feather}
PORT=${FEATHER_HTTP_PORT:-7891}
BIN="$MODDIR/bin/feather"
[ -x "$BIN" ] || { echo '! Rust daemon is missing'; exit 1; }
if [ -e "$MODDIR/disable" ] || [ -e "$MODDIR/remove" ]; then
  echo '! FeatherTune module is disabled; enable it in manager first'
  exit 1
fi
if [ -e "$DATA/stop" ]; then
  rm -f "$DATA/stop" 2>/dev/null
fi
sh "$MODDIR/service.sh" ensure >/dev/null 2>&1 || exit 1
i=0
ready=0
while [ "$i" -lt 25 ]; do
  if [ -s "$DATA/webui.token" ] && [ -S "$DATA/control.sock" ]; then
    if FEATHER_DATA="$DATA" FEATHER_MODDIR="$MODDIR" "$BIN" status 2>/dev/null | grep -qx 'runner=running'; then
      ready=1
      break
    fi
  fi
  sleep 0.2 2>/dev/null || sleep 1
  i=$((i + 1))
done
[ "$ready" = "1" ] || { echo '! FeatherTune daemon not ready; check feather.log or run ctl.sh start'; exit 1; }
token=$(cat "$DATA/webui.token" 2>/dev/null)
case "$token" in ''|*[!0-9a-f]*) echo '! WebUI token unavailable; restart daemon'; exit 1 ;; esac
[ "${#token}" -eq 64 ] || { echo '! Invalid WebUI token'; exit 1; }
am start --user 0 -a android.intent.action.VIEW -d "http://127.0.0.1:${PORT}/#token=$token" >/dev/null 2>&1 || \
  am start -a android.intent.action.VIEW -d "http://127.0.0.1:${PORT}/#token=$token" >/dev/null 2>&1 || {
  echo '! Browser could not be opened; use the manager WebUI'; exit 1;
}
echo "FeatherTune WebUI opened (127.0.0.1:${PORT})"
