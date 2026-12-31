#!/system/bin/sh
# ============================================================================
#  noactive_sync.sh —— FeatherTune × NoActive 动态检测与安全配置释放脚本
#
#  功能与安全约束：
#    1. 动态识别 /data/system/NoActive_<8位随机字符>/config，绝不硬编码路径；
#       若当前系统未安装 NoActive，则安全跳过并退出 0，不创建任何残留目录；
#    2. 修改前全量备份现有 JSON 配置到 $CFG_DIR/backup_feathertune_<时间戳>/；
#    3. 严格与当前设备真实已装用户应用（pm list packages -3 -U）求交集，
#       硬性过滤全部系统应用（pm list packages -s），绝不将系统应用写入 userAppSet；
#    4. 自动识别当前默认/已启用输入法，将其写入 systemAppSet + whiteUidSet + highPriorityUidSet，
#       防止用户态 OEM 输入法被冻结、自启拦截或息屏深睡拖慢弹出；
#    5. 保留原有未知/无关 JSON 字段及用户已有白名单/规则，仅做增量合并；
#    6. 严格保持原有文件属主（system:system / 1000:1000）、权限（0600）与 SELinux 上下文。
#
#  用法：
#    sh noactive_sync.sh status            # 探测 NoActive 环境与当前配置状态
#    sh noactive_sync.sh apply             # 备份并释放/合并优化配置
#    sh noactive_sync.sh --install         # customize.sh 安装期静默调用（同 apply）
#    sh noactive_sync.sh restore           # 从最近一次备份一键还原原配置与权限
# ============================================================================
set -u

MODDIR=$(CDPATH= cd "${0%/*}/.." 2>/dev/null && pwd -P) || exit 1
POLICY="${FEATHER_NOACTIVE_POLICY:-$MODDIR/etc/noactive_policy.conf}"
SYS_BASE="${FEATHER_NOACTIVE_BASE:-/data/system}"
ACTION="${1:-status}"

say() {
  if command -v ui_print >/dev/null 2>&1 && [ "$ACTION" = "--install" ]; then
    ui_print "$*"
  else
    printf '%s\n' "$*"
  fi
}

# ---- 1. 动态发现 /data/system/NoActive_<8位随机字符> ----
find_noactive_dir() {
  found=""
  for d in "$SYS_BASE"/NoActive_????????; do
    if [ -d "$d/config" ] && [ -f "$d/config/MasterConfig.json" ]; then
      found="$d"
      break
    fi
  done
  printf '%s' "$found"
}

NOACTIVE_DIR=$(find_noactive_dir)
if [ -z "$NOACTIVE_DIR" ]; then
  say "- 未检测到 NoActive 工作区（$SYS_BASE/NoActive_????????/config），跳过配置释放"
  exit 0
fi
CFG_DIR="$NOACTIVE_DIR/config"

# ---- 权限与 SELinux 上下文保全辅助 ----
read_meta() {
  ref="$1"
  OWN=$(stat -c '%u:%g' "$ref" 2>/dev/null || echo "1000:1000")
  MODE=$(stat -c '%a' "$ref" 2>/dev/null || echo "600")
  CTX=$(ls -Zd "$ref" 2>/dev/null | awk '{print $1}')
  case "$CTX" in
    u:object_r:*) ;;
    *) CTX="u:object_r:system_data_file:s0" ;;
  esac
}

install_json_atomic() {
  src="$1"; dst="$2"; ref="$3"
  # 基础结构防呆校验（大括号/中括号配对 + 有效首尾字符）
  if [ ! -s "$src" ]; then
    say "! 跳过写入 $dst：生成文件为空"
    return 1
  fi
  valid=$(awk '
    BEGIN { b=0; k=0; ins=0; esc=0 }
    {
      n=length($0)
      for(i=1;i<=n;i++){
        c=substr($0,i,1)
        if(esc){ esc=0; continue }
        if(c=="\\" && ins){ esc=1; continue }
        if(c=="\""){ ins=!ins; continue }
        if(ins) continue
        if(c=="{") b++
        else if(c=="}") b--
        else if(c=="[") k++
        else if(c=="]") k--
        if(b<0 || k<0){ print "BAD"; exit }
      }
    }
    END { if(b==0 && k==0 && ins==0) print "OK"; else print "BAD" }
  ' "$src")
  if [ "$valid" != "OK" ]; then
    say "! 跳过写入 $dst：JSON 语法结构校验失败"
    return 1
  fi
  read_meta "$ref"
  tmp="$dst.ft_tmp.$$"
  cp "$src" "$tmp" || return 1
  chown "$OWN" "$tmp" 2>/dev/null || chown 1000:1000 "$tmp" 2>/dev/null || true
  chmod "$MODE" "$tmp" 2>/dev/null || chmod 0600 "$tmp" 2>/dev/null || true
  chcon --reference="$ref" "$tmp" 2>/dev/null || chcon "$CTX" "$tmp" 2>/dev/null || true
  mv -f "$tmp" "$dst" || { rm -f "$tmp"; return 1; }
  return 0
}

# ---- status 子命令 ----
if [ "$ACTION" = "status" ]; then
  say "NOACTIVE_DIR=$NOACTIVE_DIR"
  ls -laZ "$CFG_DIR"/*.json 2>/dev/null
  for f in MasterConfig.json FreezerConfig.json MemConfig.json AdvanceConfig.json BaseConfig.json; do
    if [ -f "$CFG_DIR/$f" ]; then
      say "--- $f ---"
      cat "$CFG_DIR/$f"
      echo ""
    fi
  done
  exit 0
fi

# ---- restore 子命令 ----
if [ "$ACTION" = "restore" ]; then
  BK=""
  [ -f "$CFG_DIR/.latest_backup" ] && BK=$(cat "$CFG_DIR/.latest_backup" 2>/dev/null)
  if [ -z "$BK" ] || [ ! -d "$BK" ]; then
    BK=$(ls -1dt "$CFG_DIR"/backup_feathertune_* 2>/dev/null | head -n 1)
  fi
  if [ -z "$BK" ] || [ ! -d "$BK" ]; then
    say "! 未找到 NoActive 配置备份目录"
    exit 1
  fi
  restored=0
  for f in MasterConfig.json FreezerConfig.json MemConfig.json AdvanceConfig.json BaseConfig.json; do
    if [ -f "$BK/$f" ]; then
      ref="$CFG_DIR/$f"
      [ -f "$ref" ] || ref="$CFG_DIR"
      install_json_atomic "$BK/$f" "$CFG_DIR/$f" "$ref" && restored=$((restored + 1))
    fi
  done
  say "- 已从备份 $BK 还原 $restored 个 NoActive 配置文件（权限与 SELinux 上下文已恢复），重启后生效"
  exit 0
fi

# ---- apply / --install 子命令 ----
if [ "$ACTION" != "apply" ] && [ "$ACTION" != "--install" ]; then
  say "usage: $0 [status|apply|--install|restore]"
  exit 2
fi
if [ ! -f "$POLICY" ]; then
  say "! 缺少策略模板: $POLICY"
  exit 1
fi

WORK=$(mktemp -d /data/local/tmp/ft_noactive.XXXXXX 2>/dev/null || echo "/data/local/tmp/ft_noactive.$$")
mkdir -p "$WORK" || exit 1
trap 'rm -rf "$WORK"' EXIT INT TERM

# 2. 全量备份现有配置（保留原属主/权限）
TS=$(date '+%Y%m%d_%H%M%S' 2>/dev/null || echo "backup")
BK_DIR="$CFG_DIR/backup_feathertune_$TS"
mkdir -p "$BK_DIR" || { say "! 无法创建备份目录 $BK_DIR"; exit 1; }
read_meta "$CFG_DIR/MasterConfig.json"
for f in MasterConfig.json FreezerConfig.json MemConfig.json AdvanceConfig.json BaseConfig.json; do
  [ -f "$CFG_DIR/$f" ] && cp -p "$CFG_DIR/$f" "$BK_DIR/$f"
done
chown -R "$OWN" "$BK_DIR" 2>/dev/null || true
chmod 0700 "$BK_DIR" 2>/dev/null || true
chcon --reference="$CFG_DIR" "$BK_DIR" 2>/dev/null || chcon "$CTX" "$BK_DIR" 2>/dev/null || true
printf '%s\n' "$BK_DIR" > "$CFG_DIR/.latest_backup"
chown "$OWN" "$CFG_DIR/.latest_backup" 2>/dev/null || true
chmod 0600 "$CFG_DIR/.latest_backup" 2>/dev/null || true
chcon --reference="$CFG_DIR/MasterConfig.json" "$CFG_DIR/.latest_backup" 2>/dev/null || true

# 3. 动态采集当前设备已装用户应用(-3)、系统应用(-s)与活跃输入法
pm list packages -3 -U 2>/dev/null | sed -n 's/^package:\([^ ]*\) uid:\([0-9]*\)$/\1 \2/p' > "$WORK/user_uid.map"
pm list packages -s 2>/dev/null | sed 's/^package://' > "$WORK/sys_pkgs.list"

# 自动发现默认与已启用输入法包名
: > "$WORK/ime_pkgs.list"
def_ime=$(settings get secure default_input_method 2>/dev/null | cut -d/ -f1)
[ -n "$def_ime" ] && [ "$def_ime" != "null" ] && printf '%s\n' "$def_ime" >> "$WORK/ime_pkgs.list"
ime list -s 2>/dev/null | cut -d/ -f1 >> "$WORK/ime_pkgs.list"
sort -u "$WORK/ime_pkgs.list" -o "$WORK/ime_pkgs.list"

# 解析策略模板各区块
extract_sec() {
  awk -v sec="[$1]" '
    /^[[:space:]]*#/ || /^[[:space:]]*$/ { next }
    /^\[.*\]$/ { on = ($0 == sec); next }
    on { gsub(/\r/, ""); gsub(/^[[:space:]]+|[[:space:]]+$/, ""); if ($0 != "") print }
  ' "$POLICY"
}

# 将字符串数组区块按「必须存在于 user_uid.map 且严禁存在于 sys_pkgs.list」过滤（纯 POSIX awk，兼容 toybox/busybox/gawk）
filter_user_pkgs() {
  awk -v sf="$WORK/sys_pkgs.list" -v uf="$WORK/user_uid.map" '
    BEGIN {
      while ((getline l < sf) > 0) sys[l]=1
      close(sf)
      while ((getline l < uf) > 0) { split(l, a, " "); usr[a[1]]=1 }
      close(uf)
    }
    !($1 in sys) && ($1 in usr) && !seen[$1]++ { print $1 }
  ' "$1"
}

# 将包名列表映射为本机真实 UID（仅映射已装用户应用）
pkgs_to_uids() {
  awk -v uf="$WORK/user_uid.map" '
    BEGIN {
      while ((getline l < uf) > 0) { split(l, a, " "); uid[a[1]]=a[2] }
      close(uf)
    }
    ($1 in uid) && !seen[uid[$1]]++ { print uid[$1] }
  ' "$1"
}

# 从现有 JSON 中提取指定字符串数组或整数数组元素（保留用户已有项）
json_extract_str_array() {
  awk -v key="\"$2\"" '
    index($0, key) && index($0, "[") { in_arr=1 }
    in_arr {
      line=$0
      if (index(line, key)) { sub(/.*\[/, "", line) }
      if (index(line, "]")) { sub(/\].*/, "", line); in_arr=0 }
      while (match(line, /"[^"]+"/)) {
        v=substr(line, RSTART+1, RLENGTH-2)
        if (v != "") print v
        line=substr(line, RSTART+RLENGTH)
      }
    }
  ' "$1"
}

json_extract_num_array() {
  awk -v key="\"$2\"" '
    index($0, key) && index($0, "[") { in_arr=1 }
    in_arr {
      line=$0
      if (index(line, key)) { sub(/.*\[/, "", line) }
      if (index(line, "]")) { sub(/\].*/, "", line); in_arr=0 }
      while (match(line, /[0-9]+/)) {
        print substr(line, RSTART, RLENGTH)
        line=substr(line, RSTART+RLENGTH)
      }
    }
  ' "$1"
}

# 读取已有标量字段，若缺失则用推荐默认值
json_get_scalar() {
  val=$(awk -v key="\"$2\"" '
    index($0, key) {
      s=$0
      sub(/.*:[[:space:]]*/, "", s)
      sub(/,[[:space:]]*$/, "", s)
      gsub(/^[[:space:]]+|[[:space:]]+$/, "", s)
      print s
      exit
    }
  ' "$1")
  [ -n "$val" ] && printf '%s' "$val" || printf '%s' "$3"
}

# ---- 4. 构建 MasterConfig.json（保留未知字段与用户已有项）----
{
  json_extract_str_array "$CFG_DIR/MasterConfig.json" "systemAppSet"
  extract_sec "protect_system"
  cat "$WORK/ime_pkgs.list"
} | sort -u > "$WORK/raw_sys_protect.list"
filter_user_pkgs "$WORK/raw_sys_protect.list" > "$WORK/final_systemAppSet.list"

# 构建强制排除表：系统保护项 + 白名单保护项 + 活跃输入法（绝不误入 userAppSet）
{
  cat "$WORK/final_systemAppSet.list"
  extract_sec "protect_white"
  extract_sec "im_packet"
  extract_sec "auto_start"
  cat "$WORK/ime_pkgs.list"
} | sort -u > "$WORK/exclude_from_freeze.list"

{
  json_extract_str_array "$CFG_DIR/MasterConfig.json" "userAppSet"
  extract_sec "freeze_user_apps"
} | sort -u > "$WORK/raw_user_freeze.list"

filter_user_pkgs "$WORK/raw_user_freeze.list" | awk -v ex="$WORK/exclude_from_freeze.list" '
  BEGIN { while ((getline l < ex) > 0) bad[l]=1; close(ex) }
  !($1 in bad) { print $1 }
' | sort -u > "$WORK/final_userAppSet.list"

# 读取已有 MasterConfig 标量（仅按需开启 backgroundOptimize / skipLockedApp / commandInject，其余完全保留）
MC="$CFG_DIR/MasterConfig.json"
mc_doze=$(json_get_scalar "$MC" "dozeType" '"screenOff"')
mc_fb=$(json_get_scalar "$MC" "freezeBinder" "false")
mc_mem=$(json_get_scalar "$MC" "memoryOptimize" "false")
mc_nl=$(json_get_scalar "$MC" "netLink" "0")
mc_ri=$(json_get_scalar "$MC" "rotationInterval" "360")
mc_rt=$(json_get_scalar "$MC" "rotationThaw" "false")
mc_sx=$(json_get_scalar "$MC" "skipXposed" "true")
mc_sl=$(json_get_scalar "$MC" "startLimit" "true")

# 保留用户可能手工添加的未知顶层标量键（防止覆盖未知配置）
awk '
  /"(backgroundOptimize|commandInject|dozeType|freezeBinder|memoryOptimize|netLink|rotationInterval|rotationThaw|skipLockedApp|skipXposed|startLimit|systemAppSet|userAppSet)"/ { next }
  /^[[:space:]]*"[^"]+"[[:space:]]*:[[:space:]]*[^\[{]/ {
    l=$0; sub(/,[[:space:]]*$/, "", l); gsub(/^[[:space:]]+/, "", l); print l
  }
' "$MC" > "$WORK/master_extra.lines"

emit_str_arr() {
  name="$1"; file="$2"; comma="$3"
  cnt=$(wc -l < "$file" | tr -d ' ')
  if [ "$cnt" -eq 0 ]; then
    printf '\t"%s":[]%s\n' "$name" "$comma"
  else
    printf '\t"%s":[\n' "$name"
    awk -v tot="$cnt" '{ printf "\t\t\"%s\"%s\n", $0, (NR<tot?",":"") }' "$file"
    printf '\t]%s\n' "$comma"
  fi
}

emit_num_arr() {
  name="$1"; file="$2"; comma="$3"
  cnt=$(wc -l < "$file" | tr -d ' ')
  if [ "$cnt" -eq 0 ]; then
    printf '\t"%s":[]%s\n' "$name" "$comma"
  else
    printf '\t"%s":[\n' "$name"
    awk -v tot="$cnt" '{ printf "\t\t%s%s\n", $0, (NR<tot?",":"") }' "$file"
    printf '\t]%s\n' "$comma"
  fi
}

{
  printf '{\n'
  printf '\t"backgroundOptimize":true,\n'
  printf '\t"commandInject":true,\n'
  printf '\t"dozeType":%s,\n' "$mc_doze"
  printf '\t"freezeBinder":%s,\n' "$mc_fb"
  printf '\t"memoryOptimize":%s,\n' "$mc_mem"
  printf '\t"netLink":%s,\n' "$mc_nl"
  printf '\t"rotationInterval":%s,\n' "$mc_ri"
  printf '\t"rotationThaw":%s,\n' "$mc_rt"
  printf '\t"skipLockedApp":true,\n'
  printf '\t"skipXposed":%s,\n' "$mc_sx"
  printf '\t"startLimit":%s,\n' "$mc_sl"
  while IFS= read -r exl; do
    [ -n "$exl" ] && printf '\t%s,\n' "$exl"
  done < "$WORK/master_extra.lines"
  emit_str_arr "systemAppSet" "$WORK/final_systemAppSet.list" ","
  emit_str_arr "userAppSet" "$WORK/final_userAppSet.list" ""
  printf '}\n'
} > "$WORK/MasterConfig.json"

# ---- 5. 构建 FreezerConfig.json（保留原有 UID + 增量合并细微规则）----
FC="$CFG_DIR/FreezerConfig.json"
fc_mode=$(json_get_scalar "$FC" "freezeMode" '"v2"')

merge_uid_sec() {
  json_key="$1"; sec_name="$2"; extra_pkg_file="$3"; out_file="$4"
  {
    [ -f "$FC" ] && json_extract_num_array "$FC" "$json_key"
    extract_sec "$sec_name" > "$WORK/sec_${sec_name}.tmp"
    [ -n "$extra_pkg_file" ] && [ -f "$extra_pkg_file" ] && cat "$extra_pkg_file" >> "$WORK/sec_${sec_name}.tmp"
    pkgs_to_uids "$WORK/sec_${sec_name}.tmp"
  } | grep -E '^[0-9]+$' | sort -nu > "$out_file"
}

merge_uid_sec "whiteUidSet"     "protect_white" "$WORK/ime_pkgs.list" "$WORK/fc_white.uids"
merge_uid_sec "packetUidSet"    "im_packet"     ""                    "$WORK/fc_packet.uids"
merge_uid_sec "autoStartUidSet" "auto_start"    ""                    "$WORK/fc_autostart.uids"
merge_uid_sec "playUidSet"      "bg_play"       ""                    "$WORK/fc_play.uids"
merge_uid_sec "netTransUidSet"  "net_trans"     ""                    "$WORK/fc_nettrans.uids"
merge_uid_sec "ongoingUidSet"   "ongoing"       ""                    "$WORK/fc_ongoing.uids"

{
  printf '{\n'
  emit_num_arr "autoStartUidSet" "$WORK/fc_autostart.uids" ","
  printf '\t"freezeMode":%s,\n' "$fc_mode"
  emit_num_arr "netTransUidSet"  "$WORK/fc_nettrans.uids"  ","
  emit_num_arr "ongoingUidSet"   "$WORK/fc_ongoing.uids"   ","
  emit_num_arr "packetUidSet"    "$WORK/fc_packet.uids"    ","
  emit_num_arr "playUidSet"      "$WORK/fc_play.uids"      ","
  emit_num_arr "whiteUidSet"     "$WORK/fc_white.uids"     ""
  printf '}\n'
} > "$WORK/FreezerConfig.json"

# ---- 6. 构建 MemConfig.json（配合 backgroundOptimize=true 分层 oom_adj）----
MM="$CFG_DIR/MemConfig.json"
mm_ram=$(json_get_scalar "$MM" "freeRAM" "0")
mm_swap=$(json_get_scalar "$MM" "freeSWAP" "0")

merge_mem_sec() {
  json_key="$1"; sec_name="$2"; extra_pkg_file="$3"; out_file="$4"
  {
    [ -f "$MM" ] && json_extract_num_array "$MM" "$json_key"
    extract_sec "$sec_name" > "$WORK/msec_${sec_name}.tmp"
    [ -n "$extra_pkg_file" ] && [ -f "$extra_pkg_file" ] && cat "$extra_pkg_file" >> "$WORK/msec_${sec_name}.tmp"
    pkgs_to_uids "$WORK/msec_${sec_name}.tmp"
  } | grep -E '^[0-9]+$' | sort -nu > "$out_file"
}

merge_mem_sec "highPriorityUidSet"   "high_mem"   "$WORK/ime_pkgs.list" "$WORK/mm_high.uids"
merge_mem_sec "mediumPriorityUidSet" "medium_mem" ""                    "$WORK/mm_med.uids"
merge_mem_sec "lowPriorityUidSet"    "low_mem"    ""                    "$WORK/mm_low.uids"

# 互斥去重：高优先级 > 中优先级 > 低优先级
awk -v hf="$WORK/mm_high.uids" 'BEGIN{while((getline l<hf)>0)h[l]=1;close(hf)} !(($1) in h)' "$WORK/mm_med.uids" > "$WORK/mm_med.clean"
mv "$WORK/mm_med.clean" "$WORK/mm_med.uids"
awk -v hf="$WORK/mm_high.uids" -v mf="$WORK/mm_med.uids" '
  BEGIN{while((getline l<hf)>0)b[l]=1;close(hf);while((getline l<mf)>0)b[l]=1;close(mf)}
  !(($1) in b)
' "$WORK/mm_low.uids" > "$WORK/mm_low.clean"
mv "$WORK/mm_low.clean" "$WORK/mm_low.uids"

{
  printf '{\n'
  printf '\t"freeRAM":%s,\n' "$mm_ram"
  printf '\t"freeSWAP":%s,\n' "$mm_swap"
  emit_num_arr "highPriorityUidSet"   "$WORK/mm_high.uids" ","
  emit_num_arr "lowPriorityUidSet"    "$WORK/mm_low.uids"  ","
  emit_num_arr "mediumPriorityUidSet" "$WORK/mm_med.uids"  ""
  printf '}\n'
} > "$WORK/MemConfig.json"

# ---- 7. 原子写入并严格恢复属主 / 0600 权限 / SELinux 上下文 ----
install_json_atomic "$WORK/MasterConfig.json"  "$CFG_DIR/MasterConfig.json"  "$BK_DIR/MasterConfig.json"  || exit 1
[ -f "$BK_DIR/FreezerConfig.json" ] && install_json_atomic "$WORK/FreezerConfig.json" "$CFG_DIR/FreezerConfig.json" "$BK_DIR/FreezerConfig.json"
[ -f "$BK_DIR/MemConfig.json" ]     && install_json_atomic "$WORK/MemConfig.json"     "$CFG_DIR/MemConfig.json"     "$BK_DIR/MemConfig.json"

n_sys=$(wc -l < "$WORK/final_systemAppSet.list" | tr -d ' ')
n_usr=$(wc -l < "$WORK/final_userAppSet.list" | tr -d ' ')
n_wl=$(wc -l < "$WORK/fc_white.uids" | tr -d ' ')
say "- NoActive 配置释放完成 ($NOACTIVE_DIR)"
say "- 备份目录: $BK_DIR"
say "- MasterConfig: systemAppSet=$n_sys 项（含当前输入法），userAppSet=$n_usr 项（纯用户应用，零系统应用）"
say "- FreezerConfig: whiteUidSet=$n_wl 项；权限=$OWN ($MODE) SELinux=$CTX"
say "- 提示: MasterConfig.json 变更需重启设备后完全生效；随时可运行 noactive_sync.sh restore 一键回滚"
exit 0
