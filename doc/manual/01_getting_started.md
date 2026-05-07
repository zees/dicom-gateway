# Getting Started

## Prerequisites

- Rust stable toolchain — install from <https://rustup.rs>
- On Linux: `libgl-dev`, `libwayland-dev`, `libx11-dev`, `libxkbcommon-dev`, `pkg-config`

---

## Building

### Broker binary

```bash
cargo build --release
```

The binary is at `target/release/dicom-broker` (Linux) or `target\release\dicom-broker.exe` (Windows).

### Config GUI

```bash
cargo build --release --bin dicom-broker-config
```

The binary is at `target/release/dicom-broker-config` (Linux) or `target\release\dicom-broker-config.exe` (Windows).

---

## Running interactively

```bash
dicom-broker --config config.toml run
```

Press `Ctrl-C` to stop. The terminal UI shows live associations, transfer counters, and a log tail. See [Operations](06_operations.md) for details.

---

## Installation

### Linux (systemd)

**1. Install the binary and config**

```bash
sudo cp target/release/dicom-broker /usr/local/bin/
sudo mkdir -p /etc/dicom-broker
sudo cp config.toml /etc/dicom-broker/config.toml
```

**2. Create a dedicated service user**

```bash
sudo useradd --system --no-create-home --shell /usr/sbin/nologin dicom-broker
```

**3. Create the systemd unit file** at `/etc/systemd/system/dicom-broker.service`

```ini
[Unit]
Description=DICOM broker service
After=network.target

[Service]
Type=simple
ExecStart=/usr/local/bin/dicom-broker --config /etc/dicom-broker/config.toml run
Restart=on-failure
RestartSec=5
User=dicom-broker
Group=dicom-broker
KillSignal=SIGINT

[Install]
WantedBy=multi-user.target
```

**4. Enable and start**

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now dicom-broker
sudo systemctl status dicom-broker
```

**View logs:**

```bash
journalctl -u dicom-broker -f
```

---

### Windows (Service Control Manager)

All service management subcommands require an **elevated (Administrator) command prompt**.

**1. Install the service**

```cmd
dicom-broker.exe --config C:\ProgramData\DicomBroker\config.toml install
```

**2. Start / stop the service**

```cmd
dicom-broker.exe start
dicom-broker.exe stop
```

Alternatively use `services.msc`, `sc.exe`, or PowerShell.

**3. Remove the service**

```cmd
dicom-broker.exe uninstall
```

Logs are written to the path configured under `[log] file` in `config.toml`. If no file path is configured, output goes to stdout (visible when running interactively).

---

## Minimal configuration example

The following config starts the broker with a DIMSE SCP frontend forwarding to a DICOMWeb backend:

```toml
[frontend]
mode = "dimse"

[backend]
mode = "dicom_web"

[frontend.scp]
ae_title = "BROKER"
host = "0.0.0.0"
port = 11112

[dicomweb]
base_url = "https://pacs.example.org/wado"

[log]
level = "info"
```

See the [Use Cases](use_cases/index.md) chapter for complete deployment examples.
