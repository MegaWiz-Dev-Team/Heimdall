#!/usr/bin/env bash
# Tests for switch_backend.sh, install_daemons.sh and hotswap.sh.
# Fail closed: everything runs in a temp HOME with stub launchctl/curl/lsof/pgrep first on
# PATH, and the run aborts if a stub is not the one that would be called.
set -uo pipefail
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ROOT="$(mktemp -d)"; trap 'rm -rf "$ROOT"' EXIT
PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); echo "ok   - $1"; }
bad() { FAIL=$((FAIL+1)); echo "FAIL - $1"; sed 's/^/       /' "$T/out" | tail -8; }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }

M=com.asgard.heimdall-mlx; I=com.asgard.heimdall-inference; G=com.asgard.heimdall-gateway

setup() {
    local tool; T="$ROOT/$1"; mkdir -p "$T/bin" "$T/state/loaded" "$T/state/disabled" "$T/home/Library/LaunchAgents" "$T/repo" "$T/cache"
    cp -R "$REPO/scripts" "$REPO/deploy" "$T/repo/"
    cat > "$T/bin/launchctl" <<'STUB'
#!/bin/bash
S="$STUB_STATE"; echo "$*" >> "$S/calls"
label() { basename "${1##*/}" .plist; }
start() { [ -e "$S/disabled/$1" ] && exit 1; touch "$S/loaded/$1"
  [ -e "$S/loaded/com.asgard.heimdall-mlx" ] && [ -e "$S/loaded/com.asgard.heimdall-inference" ] && touch "$S/BOTH"; exit 0; }
case "$1" in
  print)   [ -e "$S/loaded/$(label "$2")" ] ;;
  list)    [ -e "$S/loaded/$2" ] ;;
  disable) touch "$S/disabled/$(label "$2")" ;;
  enable)  rm -f "$S/disabled/$(label "$2")" ;;
  bootout) l=$(label "$2"); [ -e "$S/stuck-$l" ] || rm -f "$S/loaded/$l" ;;
  unload)  rm -f "$S/loaded/$(label "$2")" ;;
  bootstrap) start "$(label "$3")" ;;
  load)    start "$(label "$2")" ;;
esac
STUB
    cat > "$T/bin/lsof" <<'STUB'
#!/bin/bash
S="$STUB_STATE"; [ -e "$S/loaded/com.asgard.heimdall-mlx" ] || [ -e "$S/loaded/com.asgard.heimdall-inference" ] || [ -e "$S/port-held" ]
STUB
    cat > "$T/bin/curl" <<'STUB'
#!/bin/bash
S="$STUB_STATE"; case "$*" in
  *:8080/health*) [ -e "$S/old-gateway" ] && { echo '{"backend":{"status":"healthy"}}'; exit 0; }
     k=$(plutil -extract EnvironmentVariables.BACKEND_KIND raw -o - "$HOME/Library/LaunchAgents/com.asgard.heimdall-gateway.plist" 2>/dev/null || echo mlx)
     echo "{\"backend\":{\"kind\":\"$k\"}}" ;;
  *:8081/*) [ -e "$S/loaded/com.asgard.heimdall-mlx" ] && exit 0
     [ -e "$S/loaded/com.asgard.heimdall-inference" ] && [ ! -e "$S/inference-broken" ] ;;
  *) exit 7 ;;
esac
STUB
    # hotswap.sh looks for real mlx_lm.server processes to kill and may spawn one.
    for tool in pgrep nohup python3; do
        printf '#!/bin/bash\necho "%s $*" >> "$STUB_STATE/calls"\nexit 1\n' "$tool" > "$T/bin/$tool"
    done
    chmod +x "$T/bin/"*
    printf '#!/bin/sh\n' > "$T/engine"; chmod +x "$T/engine"; echo x > "$T/model.gguf"; echo x > "$T/draft.gguf"
    ENVV=(HOME="$T/home" PATH="$T/bin:/usr/bin:/bin:/usr/sbin:/sbin" STUB_STATE="$T/state" USER="${USER:-u}"
        SWITCH_POLL_SEC=0 SWITCH_STOP_TRIES=3 SWITCH_READY_TRIES=3 INSTALL_POLL_SEC=0
        INFERENCE_BIN="$T/engine" INFERENCE_BIN_SHA256="$(shasum -a 256 "$T/engine" | awk '{print $1}')"
        INFERENCE_MODEL="$T/model.gguf" INFERENCE_DRAFT="$T/draft.gguf" INFERENCE_CACHE_DIR="$T/cache" INFERENCE_WEIGHT_CAP=18000000000)
    for tool in launchctl curl lsof pgrep nohup python3; do
        [ "$(env -i "${ENVV[@]}" /bin/bash -c "command -v $tool")" = "$T/bin/$tool" ] || { echo "ABORT: $tool is not the stub"; exit 99; }
    done
    # The state on a running machine: MLX and the gateway loaded, a local edit in the MLX plist.
    echo '<plist version="1.0"><dict><key>local</key><string>edit</string></dict></plist>' > "$T/home/Library/LaunchAgents/$M.plist"
    sed -e 's|{{[A-Z_]*}}|x|g' "$REPO/deploy/launchd/$G.plist" > "$T/home/Library/LaunchAgents/$G.plist"
    plutil -remove EnvironmentVariables.BACKEND_KIND "$T/home/Library/LaunchAgents/$G.plist" 2>/dev/null
    chmod 600 "$T/home/Library/LaunchAgents/$G.plist"
    cp "$T/home/Library/LaunchAgents/$M.plist" "$T/mlx.before"
    touch "$T/state/loaded/$M" "$T/state/loaded/$G" "$T/state/calls"
}
run() { env -i "${ENVV[@]}" "$@" > "$T/out" 2>&1; RC=$?; }
SW()  { run /bin/bash "$T/repo/scripts/switch_backend.sh" "$@"; }
on()  { [ -e "$T/state/loaded/$1" ]; }
off() { [ ! -e "$T/state/loaded/$1" ]; }
disabled() { [ -e "$T/state/disabled/$1" ]; }
never_both() { [ ! -e "$T/state/BOTH" ]; }
kind() { plutil -extract EnvironmentVariables.BACKEND_KIND raw -o - "$T/home/Library/LaunchAgents/$G.plist" 2>/dev/null; }
arg() { plutil -extract ProgramArguments json -o - "$T/home/Library/LaunchAgents/$I.plist" | grep -q -- "$1"; }
unchanged() { ! grep -qE '^(bootout|unload|load|bootstrap|disable|enable)' "$T/state/calls"; }

setup switch; SW inference
check "switch: succeeds" '[ $RC = 0 ]'
check "switch: inference on, mlx off" 'on $I && off $M'
check "switch: mlx cannot come back at login" 'disabled $M'
check "switch: never both at once" never_both
check "switch: gateway runs as inference" '[ "$(kind)" = inference ]'
check "switch: gateway plist keeps mode 600" '[ "$(stat -f %Lp "$T/home/Library/LaunchAgents/$G.plist")" = 600 ]'
check "switch: plist has served name and port" 'arg gemma-4-26b && arg 8081 && arg 18000000000'
SW mlx
check "back: succeeds" '[ $RC = 0 ]'
check "back: mlx on, inference off and disabled" 'on $M && off $I && disabled $I && ! disabled $M'
check "back: installed mlx plist is untouched" 'cmp -s "$T/mlx.before" "$T/home/Library/LaunchAgents/$M.plist"'
check "back: gateway runs as mlx" '[ "$(kind)" = mlx ] && never_both'

setup broken; touch "$T/state/inference-broken"; SW inference
check "engine never answers: reports failure" '[ $RC != 0 ]'
check "engine never answers: mlx is serving again" 'on $M && off $I && never_both && [ "$(kind)" = mlx ]'

setup held; touch "$T/state/port-held"; SW inference
check "port still held: inference is not started, mlx is not left disabled" 'off $I && [ $RC != 0 ] && never_both && ! disabled $M'

setup stuck; touch "$T/state/stuck-$M"; SW inference
check "mlx will not stop: inference is not started, mlx kept and enabled" 'off $I && on $M && ! disabled $M && [ $RC != 0 ] && never_both && [ "$(kind)" = mlx ]'

setup oldgw; touch "$T/state/old-gateway"; SW inference
check "old gateway: refuses and changes nothing" '[ $RC != 0 ] && unchanged'

for v in INFERENCE_BIN INFERENCE_BIN_SHA256 INFERENCE_MODEL INFERENCE_DRAFT INFERENCE_CACHE_DIR INFERENCE_WEIGHT_CAP; do
    setup "empty-$v"; ENVV+=("$v="); SW inference
    check "$v empty: refuses and changes nothing" '[ $RC != 0 ] && unchanged'
done
setup badsha; ENVV+=(INFERENCE_BIN_SHA256=00); SW inference
check "wrong binary hash: refuses and changes nothing" '[ $RC != 0 ] && unchanged'
setup nomodel; rm "$T/model.gguf"; SW inference
check "model file missing: refuses and changes nothing" '[ $RC != 0 ] && unchanged'
setup badcap; ENVV+=(INFERENCE_WEIGHT_CAP=18GB); SW inference
check "weight cap not a number: refuses" '[ $RC != 0 ] && unchanged'
setup checkonly; SW check inference
check "check: passes and changes nothing" '[ $RC = 0 ] && unchanged'

INSTALL() { touch "$T/home/Library/LaunchAgents/com.asgard.heimdall-logshipper.plist"; run /bin/bash "$T/repo/scripts/install_daemons.sh"; }
setup inst-mlx; INSTALL
check "install default: mlx only" '[ $RC = 0 ] && on $M && off $I && never_both && [ "$(kind)" = mlx ]'
setup inst-inf; ENVV+=(BACKEND_KIND=inference); INSTALL
check "install inference: inference only" '[ $RC = 0 ] && on $I && off $M && disabled $M && never_both && [ "$(kind)" = inference ]'
setup inst-inf-bad; ENVV+=(BACKEND_KIND=inference INFERENCE_MODEL=); INSTALL
check "install inference without model: changes nothing" '[ $RC != 0 ] && on $M && unchanged'
setup inst-typo; ENVV+=(BACKEND_KIND=magnitude); INSTALL
check "install unknown kind: changes nothing" '[ $RC != 0 ] && on $M && unchanged'
setup inst-active; rm "$T/state/loaded/$M"; touch "$T/state/loaded/$I"; INSTALL
check "install without a kind while inference runs: refuses" '[ $RC != 0 ] && off $M && unchanged'

setup hotswap; rm "$T/state/loaded/$M"; touch "$T/state/loaded/$I"; echo 'LLM_MODEL="gemma-4-26b"' > "$T/repo/.env"
run env HOTSWAP_POLL_TIMEOUT_SEC=2 /bin/bash "$T/repo/scripts/hotswap.sh" other
check "hotswap while inference runs: refuses, .env unchanged" '[ $RC != 0 ] && off $M && unchanged && grep -q gemma-4-26b "$T/repo/.env"'

echo "$PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] && [ "$PASS" -ge 30 ]
