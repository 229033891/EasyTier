#!/bin/bash
# EasyTier 安装/升级脚本静态检查（shellcheck + bash 语法 + 解析器冒烟）
# 用法: bash check-install.sh

set -euo pipefail

TOOL_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TARGET="${TOOL_DIR}/et-ops-common.sh"
INSTALL_SH="${TOOL_DIR}/install.sh"
UPDATE_SH="${TOOL_DIR}/update.sh"

[[ -f "$TARGET" ]] || { echo "未找到: $TARGET" >&2; exit 1; }
[[ -f "$INSTALL_SH" ]] || { echo "未找到: $INSTALL_SH" >&2; exit 1; }
[[ -f "$UPDATE_SH" ]] || { echo "未找到: $UPDATE_SH" >&2; exit 1; }

echo "[check] bash -n ${TARGET}"
bash -n "$TARGET"
echo "[check] bash -n ${INSTALL_SH}"
bash -n "$INSTALL_SH"
echo "[check] bash -n ${UPDATE_SH}"
bash -n "$UPDATE_SH"

# 入口脚本不得互相调用（忽略注释行）
if grep -vE '^[[:space:]]*#' "$INSTALL_SH" | grep -qE '(^|[[:space:]])(exec|bash|source|\.)[[:space:]]+[^[:space:]]*update\.sh'; then
  echo "[fail] install.sh 不得调用 update.sh" >&2
  exit 1
fi
if grep -vE '^[[:space:]]*#' "$UPDATE_SH" | grep -qE '(^|[[:space:]])(exec|bash|source|\.)[[:space:]]+[^[:space:]]*install\.sh'; then
  echo "[fail] update.sh 不得调用 install.sh" >&2
  exit 1
fi
grep -q 'et-ops-common.sh' "$INSTALL_SH" || {
  echo "[fail] install.sh 未引用 et-ops-common.sh" >&2
  exit 1
}
grep -q 'et-ops-common.sh' "$UPDATE_SH" || {
  echo "[fail] update.sh 未引用 et-ops-common.sh" >&2
  exit 1
}

if command -v shellcheck >/dev/null 2>&1; then
  echo "[check] shellcheck ${TARGET}"
  shellcheck -x -e SC1091,SC2034 "$TARGET"
else
  echo "[warn] 未安装 shellcheck，已跳过（Debian/Ubuntu: apt install shellcheck）"
fi

echo "[check] parser smoke tests"
HELPERS="$(awk '
  /^normalize_host_input\(\)/ {keep=1}
  /^json_escape_string\(\)/ {exit}
  keep {print}
' "$TARGET")"
err() { echo "$*" >&2; }
# shellcheck disable=SC1090
eval "$HELPERS"

fail=0
assert_eq() {
  local got="$1" want="$2" label="$3"
  if [[ "$got" != "$want" ]]; then
    echo "[fail] $label: got='$got' want='$want'" >&2
    fail=1
  fi
}

assert_eq "$(normalize_host_input 'udp://example.com:22020/admin')" "example.com" "udp URL host"
assert_eq "$(normalize_host_input 'ws://[2001:db8::1]:22020/tok')" "2001:db8::1" "ws IPv6 URL host"
assert_eq "$(normalize_host_input '2001:db8::1')" "2001:db8::1" "bare IPv6"
assert_eq "$(normalize_host_input 'https://a.b/c')" "a.b" "https host"
assert_eq "$(normalize_host_input 'host.example:443')" "host.example" "host:port"

parse_config_server_url 'udp://h:22020/admin'
assert_eq "$CS_HOST" "h" "parse host"
assert_eq "$CS_PORT" "22020" "parse port"
assert_eq "$CS_TOKEN" "admin" "parse token"
assert_eq "$CS_SCHEME" "udp" "parse scheme"

parse_config_server_url '"udp://[2001:db8::2]:22020/my.token"'
assert_eq "$CS_HOST" "2001:db8::2" "quoted IPv6 host"
assert_eq "$CS_TOKEN" "my.token" "quoted token"

parse_config_server_url 'wss://et.example.com/__et_ws/admin'
assert_eq "$CS_SCHEME" "wss" "parse wss scheme"
assert_eq "$CS_HOST" "et.example.com" "parse wss host"
assert_eq "$CS_PORT" "" "parse wss implicit port"
assert_eq "$CS_TOKEN" "admin" "parse wss token after __et_ws prefix"

parse_config_server_url 'ws://127.0.0.1:22020/__et_ws/my-token'
assert_eq "$CS_PORT" "22020" "parse ws port"
assert_eq "$CS_TOKEN" "my-token" "parse ws token after __et_ws prefix"

assert_eq "$(build_config_server_url udp 2001:db8::1 22020 admin)" \
  "udp://[2001:db8::1]:22020/admin" "build IPv6 URL"
assert_eq "$(build_config_server_url 'udp,ws' example.com 22020 admin)" \
  "udp://example.com:22020/admin" "build from listen list"
assert_eq "$(build_config_server_url wss et.example.com 443 admin)" \
  "wss://et.example.com/__et_ws/admin" "build wss URL omits 443"
assert_eq "$(build_config_server_url wss et.example.com 8443 admin)" \
  "wss://et.example.com:8443/__et_ws/admin" "build wss URL explicit port"
assert_eq "$(build_config_server_url ws 127.0.0.1 22020 admin)" \
  "ws://127.0.0.1:22020/__et_ws/admin" "build ws URL"
assert_eq "$(build_config_server_url ws '[2001:db8::1]' 22020 admin)" \
  "ws://[2001:db8::1]:22020/__et_ws/admin" "build ws URL bracketed IPv6"
API_PORT=22020
NGINX_HTTPS_PROXY=no
assert_eq "$(build_config_server_url 'api-ws' example.com 22020 admin)" \
  "ws://example.com:22020/__et_ws/admin" "build api-ws client URL"
assert_eq "$(primary_config_scheme 'ws,api-ws')" "ws" "primary scheme"
assert_eq "$(primary_config_scheme 'udp,api-ws')" "udp" "primary skips api-ws"
assert_eq "$(primary_config_scheme 'api-ws')" "" "api-ws-only has no dial scheme"
assert_eq "$(primary_config_scheme 'tcp')" "" "removed tcp has no dial scheme"
assert_eq "$(primary_config_scheme 'tcp,api-ws')" "" "removed tcp skipped before api-ws"

validate_config_token admin || { echo "[fail] validate admin" >&2; fail=1; }
if validate_config_token 'bad token'; then
  echo "[fail] expected reject for space in token" >&2
  fail=1
fi

grep -q '229033891/EasyTier' "$TARGET" || {
  echo "[fail] GITHUB_REPO 未指向 229033891/EasyTier" >&2
  fail=1
}
grep -q 'RELEASES_PAGE' "$TARGET" || {
  echo "[fail] 缺少 RELEASES_PAGE" >&2
  fail=1
}
grep -q 'setup_nat_forwarding' "$TARGET" || {
  echo "[fail] 缺少 setup_nat_forwarding" >&2
  fail=1
}
grep -q 'reconcile_nat_from_runtime' "$TARGET" || {
  echo "[fail] 缺少 reconcile_nat_from_runtime" >&2
  fail=1
}
grep -q 'parse_config_protocol_needs' "$TARGET" || {
  echo "[fail] 缺少 parse_config_protocol_needs" >&2
  fail=1
}
grep -q 'format_config_firewall_ports' "$TARGET" || {
  echo "[fail] 缺少 format_config_firewall_ports（udp,ws 防火墙提示）" >&2
  fail=1
}

HELPERS_FW="$(awk '
  /^parse_config_protocol_needs\(\)/ {keep=1}
  /^should_open_extra_core_listeners\(\)/ {exit}
  keep {print}
' "$TARGET")"
eval "$HELPERS_FW"
CONFIG_PORT=22020
API_PORT=22020
CONFIG_PROTOCOL='udp,ws'
parse_config_protocol_needs
assert_eq "$NEED_CONFIG_UDP" "1" "udp,ws needs udp"
assert_eq "$NEED_CONFIG_TCP" "1" "udp,ws needs ws TCP"
assert_eq "$(format_config_firewall_ports)" "UDP 22020, TCP 22020" "udp,ws firewall hint"
CONFIG_PROTOCOL='tcp'
parse_config_protocol_needs
assert_eq "$NEED_CONFIG_UDP" "0" "removed tcp no longer needs udp"
assert_eq "$NEED_CONFIG_TCP" "0" "removed tcp no longer opens config TCP"
CONFIG_PROTOCOL='udp'
parse_config_protocol_needs
assert_eq "$NEED_CONFIG_UDP" "1" "udp-only needs udp"
assert_eq "$NEED_CONFIG_TCP" "0" "udp-only no tcp"
assert_eq "$(format_config_firewall_ports)" "UDP 22020" "udp-only firewall hint"
CONFIG_PROTOCOL='udp,api-ws'
parse_config_protocol_needs
assert_eq "$NEED_CONFIG_UDP" "1" "udp,api-ws needs udp"
assert_eq "$NEED_CONFIG_TCP" "0" "udp,api-ws no config TCP"
assert_eq "$(format_config_firewall_ports)" "UDP 22020" "udp,api-ws firewall hint"
CONFIG_PROTOCOL='api-ws'
parse_config_protocol_needs
assert_eq "$NEED_CONFIG_UDP" "0" "api-ws-only no udp"
assert_eq "$NEED_CONFIG_TCP" "0" "api-ws-only no config TCP"
assert_eq "$(format_config_firewall_ports)" "api-ws via API TCP 22020（或 Nginx 443）" "api-ws-only firewall hint"

# log/warn 必须走 stderr，避免 $(get_latest_release_tag) 等命令替换污染 stdout
echo "[check] log/warn stderr"
grep -qE '^log\(\)[[:space:]]*\{[[:space:]]*echo.*>&2' "$TARGET" || {
  echo "[fail] log() 必须输出到 stderr（tag 命令替换依赖此项）" >&2
  fail=1
}
grep -qE '^warn\(\)[[:space:]]*\{[[:space:]]*echo.*>&2' "$TARGET" || {
  echo "[fail] warn() 必须输出到 stderr" >&2
  fail=1
}
grep -q 'update_ok:-no' "$TARGET" || {
  echo "[fail] update 失败 EXIT trap 应使用 \${update_ok:-no}" >&2
  fail=1
}
grep -q '_read_unit_exec_start' "$TARGET" || {
  echo "[fail] 缺少 _read_unit_exec_start（systemd unit 端口解析）" >&2
  fail=1
}
grep -q 'web_from_unit=yes' "$TARGET" || {
  echo "[fail] load_runtime_config 应以 ET-web unit 端口为准" >&2
  fail=1
}

# set -e 回归：函数末尾 `[[ -n ]] && assign` 失败不得导致静默退出
echo "[check] set -e helper return status"
SET_E_SMOKE="$(mktemp)"
cat >"$SET_E_SMOKE" <<'EOF'
set -euo pipefail
INSTALL_PATH="/tmp/et-ops-set-e-$$"
mkdir -p "$INSTALL_PATH"
# shellcheck source=et-ops-common.sh
source "$1"
# 无 install-options.env、无 NAT：这两步在旧版会因 `[[ ]] &&` 返回 1 触发 set -e
load_install_options
reconcile_nat_from_runtime
_parse_web_exec_start ""
_parse_core_config_server ""
echo OK
EOF
if ! bash "$SET_E_SMOKE" "$TARGET"; then
  echo "[fail] set -e smoke: load_install_options / reconcile_nat_from_runtime 不应在空配置下失败" >&2
  rm -f "$SET_E_SMOKE"
  fail=1
else
  rm -f "$SET_E_SMOKE"
fi
rm -rf "/tmp/et-ops-set-e-$$" 2>/dev/null || true

if (( fail )); then
  echo "[fail] parser smoke tests failed" >&2
  exit 1
fi

echo "[ok] install.sh / update.sh / et-ops-common.sh 检查通过（入口互不调用）"
