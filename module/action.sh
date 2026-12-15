#!/system/bin/sh
# Open the authenticated browser WebUI; mode changes remain explicit CLI operations.
MODDIR=$(CDPATH= cd "${0%/*}" 2>/dev/null && pwd -P) || exit 1
DATA=${FEATHER_DATA:-/data/adb/feather}
BIN="$MODDIR/bin/feather"
[ -x "$BIN" ] || { echo '! Rust daemon is missing'; exit 1; }
sh "$MODDIR/service.sh" ensure >/dev/null 2>&1 || exit 1
i=0
while [ ! -s "$DATA/webui.token" ] && [ "$i" -lt 25 ]; do
  sleep 0.2 2>/dev/null || sleep 1
  i=$((i + 1))
done
token=$(cat "$DATA/webui.token" 2>/dev/null)
case "$token" in ''|*[!0-9a-f]*) echo '! WebUI token unavailable; restart daemon'; exit 1 ;; esac
[ "${#token}" -eq 64 ] || { echo '! Invalid WebUI token'; exit 1; }
am start -a android.intent.action.VIEW -d "http://127.0.0.1:7891/#token=$token" >/dev/null 2>&1 || {
  echo '! Browser could not be opened; use the manager WebUI'; exit 1;
}
echo 'FeatherTune WebUI opened'
