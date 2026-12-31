#!/system/bin/sh
# 稳定的 CLI / WebUI 入口。生命周期命令交给 service.sh，其余交给守护进程。
BINDIR=$(CDPATH= cd "${0%/*}" 2>/dev/null && pwd -P) || exit 1
MODDIR=${BINDIR%/*}
export FEATHER_MODDIR="$MODDIR" FEATHER_WEBROOT="$MODDIR/webroot"
case "${1:-}" in
  start|stop|restart) exec sh "$MODDIR/service.sh" "$1" ;;
  noactive) shift; exec sh "$BINDIR/noactive_sync.sh" "$@" ;;
esac
[ -x "$BINDIR/feather" ] || { echo "err=no_binary" >&2; exit 1; }
exec "$BINDIR/feather" "$@"
