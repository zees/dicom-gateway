#!/usr/bin/env bash
# Installs a DICOM Gateway configuration as a systemd service.
#
# This is a thin wrapper around `dicom-gateway service install`, which holds the
# actual platform logic. Prefer calling that directly:
#
#   dicom-gateway --config gateway.toml service install                  # user scope
#   sudo dicom-gateway --config gateway.toml service install --scope system
#
# Services run **in place**: ExecStart points at the binary and the .toml where
# they already are, so logs/ and the archive stay next to the config. One
# service is installed per configuration file, named dicom-gateway-<stem>.
#
# Usage:
#   ./install-service.sh                                  # ./config.toml, user scope
#   ./install-service.sh --config gateway.toml
#   sudo ./install-service.sh --config gateway.toml --scope system
#
# Options:
#   --binary PATH   dicom-gateway binary (default: alongside this script)
#   --config PATH   configuration file (default: config.toml alongside this script)
#   --scope SCOPE   user (default) or system
#   --user NAME     account a system-scope service runs as (default: invoking user)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BINARY_PATH="$SCRIPT_DIR/dicom-gateway"
CONFIG_PATH="$SCRIPT_DIR/config.toml"
SCOPE="user"
RUN_AS=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --binary) BINARY_PATH="$2"; shift 2 ;;
        --config) CONFIG_PATH="$2"; shift 2 ;;
        --scope)  SCOPE="$2";       shift 2 ;;
        --user)   RUN_AS="$2";      shift 2 ;;
        -h|--help) sed -n '2,25p' "${BASH_SOURCE[0]}"; exit 0 ;;
        *) echo "Unknown option: $1" >&2; exit 1 ;;
    esac
done

if [[ ! -x "$BINARY_PATH" ]]; then
    echo "Error: binary not found or not executable: $BINARY_PATH" >&2
    exit 1
fi

if [[ ! -f "$CONFIG_PATH" ]]; then
    echo "Error: config file not found: $CONFIG_PATH" >&2
    exit 1
fi

case "$SCOPE" in
    user)
        if [[ "$EUID" -eq 0 ]]; then
            echo "Error: --scope user installs into the invoking user's systemd instance;" >&2
            echo "       do not run it as root. Use --scope system instead." >&2
            exit 1
        fi
        ;;
    system)
        if [[ "$EUID" -ne 0 ]]; then
            echo "Error: --scope system requires root (use sudo)." >&2
            exit 1
        fi
        ;;
    *)
        echo "Error: --scope must be 'user' or 'system'." >&2
        exit 1
        ;;
esac

ARGS=(--config "$CONFIG_PATH" service install --scope "$SCOPE")
[[ -n "$RUN_AS" ]] && ARGS+=(--user "$RUN_AS")

echo "Binary : $BINARY_PATH"
echo "Config : $CONFIG_PATH"
echo "Scope  : $SCOPE"

"$BINARY_PATH" "${ARGS[@]}"

# ── Verify it is actually up ──────────────────────────────────────────────────

sleep 2
"$BINARY_PATH" --config "$CONFIG_PATH" service status --scope "$SCOPE"

STATE="$("$BINARY_PATH" --config "$CONFIG_PATH" service status --scope "$SCOPE" --json |
         sed -n 's/.*"state":"\([a-z_]*\)".*/\1/p')"

if [[ "$STATE" != "running" ]]; then
    UNIT="dicom-gateway-$(basename "${CONFIG_PATH%.*}").service"
    echo "Error: service is not running (state: $STATE). Check logs with:" >&2
    if [[ "$SCOPE" == "user" ]]; then
        echo "  journalctl --user -u $UNIT -n 50" >&2
    else
        echo "  journalctl -u $UNIT -n 50" >&2
    fi
    echo "  or the instance's own log in $(dirname "$CONFIG_PATH")/logs/" >&2
    exit 1
fi
