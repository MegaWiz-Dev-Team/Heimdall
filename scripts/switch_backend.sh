#!/usr/bin/env bash
# Put one text-LLM engine on :8081 and keep the other one off, also after a reboot.
#
#   scripts/switch_backend.sh check inference   # validate inputs, change nothing
#   scripts/switch_backend.sh inference         # mlx_lm.server -> magnitude-engine
#   scripts/switch_backend.sh mlx               # back to mlx_lm.server
#
# Touches three launchd jobs only: heimdall-mlx, heimdall-inference and
# heimdall-gateway. The VLM servers and the log shipper are left alone.
#
# The two engines do not fit in memory together, so the order is always: stop one,
# see :8081 free, start the other. The engine that is off is also `disable`d, because
# its plist has RunAtLoad and would come back beside the other one at next login.
# If the new engine does not answer, the previous one is started again.
#
# Inputs for `inference`, from the environment or .env (none has a default):
#   INFERENCE_BIN, INFERENCE_BIN_SHA256   the pinned engine binary and its hash
#   INFERENCE_MODEL, INFERENCE_DRAFT      GGUF files
#   INFERENCE_CACHE_DIR                   kernel tuning cache (created if missing)
#   INFERENCE_WEIGHT_CAP                  bytes
#
# `render inference PATH` only writes the plist (used by install_daemons.sh).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="${HEIMDALL_PROJECT_DIR:-$(dirname "$SCRIPT_DIR")}"
AGENTS="$HOME/Library/LaunchAgents"
DOMAIN="gui/$(id -u)"
MLX=com.asgard.heimdall-mlx
INFERENCE=com.asgard.heimdall-inference
GATEWAY=com.asgard.heimdall-gateway
SERVED_MODEL=gemma-4-26b
BACKEND=http://127.0.0.1:8081
GATEWAY_URL=http://127.0.0.1:8080
POLL="${SWITCH_POLL_SEC:-2}"
STOP_TRIES="${SWITCH_STOP_TRIES:-45}"
READY_TRIES="${SWITCH_READY_TRIES:-300}"

say() { echo "[switch_backend] $*"; }
die() { echo "[switch_backend] ERROR: $*" >&2; exit 1; }

loaded() { launchctl print "$DOMAIN/$1" >/dev/null 2>&1; }
port_free() { ! lsof -nP -iTCP:8081 -sTCP:LISTEN >/dev/null 2>&1; }

# Read one key from .env without executing the file.
from_env_file() {
    [ -f "$PROJECT_DIR/.env" ] || return 0
    sed -n "s/^$1=//p" "$PROJECT_DIR/.env" | tail -1 | sed -e 's/^"\(.*\)"$/\1/' -e "s/^'\(.*\)'\$/\1/"
}

check_inference() {
    local name value
    for name in INFERENCE_BIN INFERENCE_BIN_SHA256 INFERENCE_MODEL INFERENCE_DRAFT \
                INFERENCE_CACHE_DIR INFERENCE_WEIGHT_CAP; do
        value="${!name:-$(from_env_file "$name")}"
        [ -n "$value" ] || die "$name is not set"
        case "$value" in *'|'*|*'&'*|*'<'*|*'\'*) die "$name has a character the plist cannot take" ;; esac
        printf -v "$name" '%s' "$value"
    done
    case "$INFERENCE_WEIGHT_CAP" in *[!0-9]*) die "INFERENCE_WEIGHT_CAP must be a whole number of bytes" ;; esac
    [ -x "$INFERENCE_BIN" ] || die "INFERENCE_BIN is not an executable file: $INFERENCE_BIN"
    [ -s "$INFERENCE_MODEL" ] || die "INFERENCE_MODEL is missing or empty: $INFERENCE_MODEL"
    [ -s "$INFERENCE_DRAFT" ] || die "INFERENCE_DRAFT is missing or empty: $INFERENCE_DRAFT"
    local sha
    sha="$(shasum -a 256 "$INFERENCE_BIN" | awk '{print $1}')"
    [ "$sha" = "$INFERENCE_BIN_SHA256" ] || die "INFERENCE_BIN is not the pinned build (sha256 $sha)"
}

render_inference() {
    local out="$1"
    sed -e "s|{{PROJECT_DIR}}|$PROJECT_DIR|g" \
        -e "s|{{HOME}}|$HOME|g" \
        -e "s|{{INFERENCE_BIN}}|$INFERENCE_BIN|g" \
        -e "s|{{INFERENCE_MODEL}}|$INFERENCE_MODEL|g" \
        -e "s|{{INFERENCE_DRAFT}}|$INFERENCE_DRAFT|g" \
        -e "s|{{INFERENCE_CACHE_DIR}}|$INFERENCE_CACHE_DIR|g" \
        -e "s|{{INFERENCE_WEIGHT_CAP}}|$INFERENCE_WEIGHT_CAP|g" \
        "$PROJECT_DIR/deploy/launchd/$INFERENCE.plist" > "$out.tmp"
    if grep -q '{{' "$out.tmp" || ! plutil -lint "$out.tmp" >/dev/null; then
        rm -f "$out.tmp"
        die "rendered $INFERENCE plist is not valid"
    fi
    mv "$out.tmp" "$out"
}

stop_job() {
    local i
    if loaded "$1"; then
        say "stopping $1"
        launchctl bootout "$DOMAIN/$1" || true
        for ((i = 0; i < STOP_TRIES; i++)); do
            loaded "$1" || break
            sleep "$POLL"
        done
    fi
    ! loaded "$1"
}

start_job() {
    say "starting $1"
    launchctl enable "$DOMAIN/$1" || return 1
    loaded "$1" || launchctl bootstrap "$DOMAIN" "$AGENTS/$1.plist"
}

wait_port_free() {
    local i
    for ((i = 0; i < STOP_TRIES; i++)); do
        port_free && return 0
        sleep "$POLL"
    done
    return 1
}

# The engine is up when it completes a chat; /v1/models alone answers too early.
backend_answers() {
    curl -sf -m 60 "$BACKEND/v1/chat/completions" -H 'content-type: application/json' \
        -d "{\"model\":\"$SERVED_MODEL\",\"max_tokens\":1,\"temperature\":0,\"chat_template_kwargs\":{\"enable_thinking\":false},\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}" \
        >/dev/null 2>&1
}

wait_ready() {
    local i
    for ((i = 0; i < READY_TRIES; i++)); do
        backend_answers && return 0
        sleep "$POLL"
    done
    return 1
}

gateway_kind() {
    # 503 (backend down) still carries the body, so no -f here.
    curl -s -m 5 "$GATEWAY_URL/health" 2>/dev/null | plutil -extract backend.kind raw -o - - 2>/dev/null || true
}

# Set the gateway's backend kind and restart it; true once it reports that kind.
set_gateway() {
    local kind="$1" plist="$AGENTS/$GATEWAY.plist" i
    plutil -replace EnvironmentVariables.BACKEND_KIND -string "$kind" "$plist" || return 1
    chmod 600 "$plist"   # it holds API keys
    if [ "$kind" = inference ]; then
        # In the plist it wins over .env, which hotswap.sh rewrites.
        plutil -replace EnvironmentVariables.LLM_MODEL -string "$SERVED_MODEL" "$plist" || return 1
    else
        plutil -remove EnvironmentVariables.LLM_MODEL "$plist" >/dev/null 2>&1 || true
    fi
    stop_job "$GATEWAY" || return 1
    start_job "$GATEWAY" || return 1
    for ((i = 0; i < STOP_TRIES; i++)); do
        [ "$(gateway_kind)" = "$kind" ] && return 0
        sleep "$POLL"
    done
    return 1
}

# Stop $1, then start $2. Never starts $2 while anything holds :8081.
swap_jobs() {
    launchctl disable "$DOMAIN/$1" || return 1
    stop_job "$1" || return 1
    wait_port_free || { say ":8081 is still in use"; return 1; }
    start_job "$2" || return 1
    wait_ready
}

# MLX is enabled again even if it cannot start now, so a reboot brings it back.
roll_back_to_mlx() {
    launchctl enable "$DOMAIN/$MLX"
    if loaded "$MLX" && ! loaded "$INFERENCE" && backend_answers; then return 0; fi
    swap_jobs "$INFERENCE" "$MLX" && return 0
    launchctl enable "$DOMAIN/$MLX"
    return 1
}

main() {
    local mode="${1:-}"
    case "$mode" in
        check)
            [ "${2:-}" = inference ] || die "usage: switch_backend.sh check inference"
            check_inference
            say "inputs are valid; nothing was changed"
            return 0 ;;
        render)
            [ "${2:-}" = inference ] && [ -n "${3:-}" ] || die "usage: switch_backend.sh render inference PATH"
            check_inference
            mkdir -p "$INFERENCE_CACHE_DIR" "$PROJECT_DIR/logs"
            render_inference "$3"
            return 0 ;;
        inference|mlx) ;;
        *) die "usage: switch_backend.sh [check] inference | mlx" ;;
    esac

    [ -f "$AGENTS/$GATEWAY.plist" ] || die "$GATEWAY is not installed"
    [ -f "$AGENTS/$MLX.plist" ] || die "$MLX is not installed; it is the way back"

    if [ "$mode" = inference ]; then
        check_inference
        ! loaded "$INFERENCE" || die "$INFERENCE is already loaded"
        loaded "$MLX" || die "$MLX is not loaded; :8081 is not in the expected state"
        [ "$(gateway_kind)" = mlx ] || die "the running gateway does not report backend kind 'mlx'; deploy a gateway with BACKEND_KIND first"
        mkdir -p "$INFERENCE_CACHE_DIR" "$PROJECT_DIR/logs"
        render_inference "$AGENTS/$INFERENCE.plist"
        # Gateway first: from here on no request can hot-swap MLX back in.
        if ! set_gateway inference; then
            set_gateway mlx || true
            die "the gateway did not report backend kind 'inference'; $MLX was not touched"
        fi
        if swap_jobs "$MLX" "$INFERENCE"; then
            say "OK: $INFERENCE serves $SERVED_MODEL on :8081; $MLX is off and disabled"
            return 0
        fi
        say "$INFERENCE did not come up; going back to $MLX"
        roll_back_to_mlx || die "ROLLBACK FAILED: nothing serves :8081"
        set_gateway mlx || die "$MLX is back, but the gateway did not restart as mlx"
        die "switch failed; $MLX is serving again"
    fi

    # The installed MLX plist is used as it is: it is the state to return to.
    swap_jobs "$INFERENCE" "$MLX" || die "$MLX did not come up on :8081"
    set_gateway mlx || die "$MLX serves :8081, but the gateway did not restart as mlx"
    say "OK: $MLX serves $SERVED_MODEL on :8081; $INFERENCE is off and disabled"
}

main "$@"
