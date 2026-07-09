# DICOM Gateway — Building & Installation

## Building

Prerequisites: Rust toolchain (stable) — see <https://rustup.rs>.

```bash
cargo build --release
```

The resulting binary is at `target/release/dicom-gateway` (Linux) or
`target\release\dicom-gateway.exe` (Windows).

---

## Running interactively

On both platforms the gateway can be run in the foreground without installing a service:

```bash
dicom-gateway --config config.toml run
```

Press `Ctrl-C` to stop.

---

## Installation

### Linux (systemd)

**1. Install the binary and config**

```bash
sudo cp target/release/dicom-gateway /usr/local/bin/
sudo mkdir -p /etc/dicom-gateway
sudo cp config.toml /etc/dicom-gateway/config.toml
```

**2. Create a dedicated service user**

```bash
sudo useradd --system --no-create-home --shell /usr/sbin/nologin dicom-gateway
```

**3. Create the systemd unit file**

`/etc/systemd/system/dicom-gateway.service`:

```ini
[Unit]
Description=DICOM Gateway service
After=network.target

[Service]
Type=simple
ExecStart=/usr/local/bin/dicom-gateway --config /etc/dicom-gateway/config.toml run
Restart=on-failure
RestartSec=5
User=dicom-gateway
Group=dicom-gateway
KillSignal=SIGINT

[Install]
WantedBy=multi-user.target
```

**4. Enable and start**

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now dicom-gateway
sudo systemctl status dicom-gateway
```

**View logs:**

```bash
journalctl -u dicom-gateway -f
```

---

### Windows (Service Control Manager)

All service management subcommands require an **elevated (Administrator) command prompt**.

**1. Install the service**

```cmd
dicom-gateway.exe --config C:\ProgramData\DicomGateway\config.toml install
```

**2. Start / stop the service**

```cmd
dicom-gateway.exe start
dicom-gateway.exe stop
```

Alternatively use `services.msc`, `sc.exe`, or PowerShell.

**3. Remove the service**

```cmd
dicom-gateway.exe uninstall
```

**Logs** are written to the path configured under `[log] file` in `config.toml`.
If no file is configured, output goes to stdout (visible when running interactively).
