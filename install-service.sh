#!/usr/bin/env bash
# Installs and starts the DicomGateway systemd service.
#
# Usage:
#   sudo ./install-service.sh
#   sudo ./install-service.sh --config /path/to/config.toml
#   sudo ./install-service.sh --binary /path/to/dicom-gateway --config /path/to/config.toml
#
# Options:
#   --binary PATH   Path to the dicom-gateway binary (default: dicom-gateway in the same dir)
#   --config PATH   Path to config.toml (default: config.toml in the same dir)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BINARY_PATH="$SCRIPT_DIR/dicom-gateway"
CONFIG_PATH="$SCRIPT_DIR/config.toml"

SERVICE_NAME="dicom-gateway"
SERVICE_USER="dicom-gateway"
INSTALL_BIN="/usr/local/bin/dicom-gateway"
INSTALL_CONFIG_DIR="/etc/dicom-gateway"
INSTALL_CONFIG="$INSTALL_CONFIG_DIR/config.toml"
UNIT_FILE="/etc/systemd/system/dicom-gateway.service"

# ── Parse arguments ───────────────────────────────────────────────────────────

while [[ $# -gt 0 ]]; do
    case "$1" in
        --binary)
            BINARY_PATH="$2"; shift 2 ;;
        --config)
            CONFIG_PATH="$2"; shift 2 ;;
        *)
            echo "Unknown option: $1" >&2
            exit 1 ;;
    esac
done

# ── Require root ──────────────────────────────────────────────────────────────

if [[ "$EUID" -ne 0 ]]; then
    echo "Error: this script must be run as root (use sudo)." >&2
    exit 1
fi

# ── Validate inputs ───────────────────────────────────────────────────────────

if [[ ! -f "$BINARY_PATH" ]]; then
    echo "Error: binary not found: $BINARY_PATH" >&2
    exit 1
fi

if [[ ! -f "$CONFIG_PATH" ]]; then
    echo "Error: config file not found: $CONFIG_PATH" >&2
    exit 1
fi

echo "Binary : $BINARY_PATH"
echo "Config : $CONFIG_PATH"

# ── Remove existing installation if present ───────────────────────────────────

if systemctl list-unit-files --quiet "$SERVICE_NAME.service" &>/dev/null && \
   systemctl cat "$SERVICE_NAME.service" &>/dev/null; then
    echo "Existing service found — removing..."
    systemctl stop "$SERVICE_NAME" 2>/dev/null || true
    systemctl disable "$SERVICE_NAME" 2>/dev/null || true
    rm -f "$UNIT_FILE"
    systemctl daemon-reload
fi

# ── Create service user ───────────────────────────────────────────────────────

if ! id "$SERVICE_USER" &>/dev/null; then
    echo "Creating service user '$SERVICE_USER'..."
    useradd --system --no-create-home --shell /usr/sbin/nologin "$SERVICE_USER"
else
    echo "Service user '$SERVICE_USER' already exists."
fi

# ── Install binary and config ─────────────────────────────────────────────────

echo "Installing binary to $INSTALL_BIN..."
cp "$BINARY_PATH" "$INSTALL_BIN"
chmod 755 "$INSTALL_BIN"

echo "Installing config to $INSTALL_CONFIG..."
mkdir -p "$INSTALL_CONFIG_DIR"
cp "$CONFIG_PATH" "$INSTALL_CONFIG"
chown -R "$SERVICE_USER:$SERVICE_USER" "$INSTALL_CONFIG_DIR"
chmod 640 "$INSTALL_CONFIG"

# ── Write systemd unit file ───────────────────────────────────────────────────

echo "Writing $UNIT_FILE..."
cat > "$UNIT_FILE" <<EOF
[Unit]
Description=DICOM gateway service
After=network.target

[Service]
Type=simple
ExecStart=$INSTALL_BIN --config $INSTALL_CONFIG run
Restart=on-failure
RestartSec=5
User=$SERVICE_USER
Group=$SERVICE_USER
KillSignal=SIGINT

[Install]
WantedBy=multi-user.target
EOF

# ── Enable and start ──────────────────────────────────────────────────────────

echo "Reloading systemd..."
systemctl daemon-reload

echo "Enabling service..."
systemctl enable "$SERVICE_NAME"

echo "Starting service..."
systemctl start "$SERVICE_NAME"

# ── Verify the service is running ─────────────────────────────────────────────

sleep 2
STATUS="$(systemctl is-active "$SERVICE_NAME" 2>/dev/null || true)"
if [[ "$STATUS" == "active" ]]; then
    echo "Service '$SERVICE_NAME' is running."
else
    echo "Error: service '$SERVICE_NAME' is not running (status: $STATUS). Check logs with:" >&2
    echo "  journalctl -u $SERVICE_NAME -n 50" >&2
    exit 1
fi
