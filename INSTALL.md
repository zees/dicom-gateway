# dicom-broker — Building & Installation

## Building

Prerequisites: Rust toolchain (stable) — see <https://rustup.rs>.

```bash
cargo build --release
```

The resulting binary is at `target/release/dicom-broker` (Linux) or
`target\release\dicom-broker.exe` (Windows).

---

## Running interactively

On both platforms the broker can be run in the foreground without installing a service:

```bash
dicom-broker --config config.toml run
```

Press `Ctrl-C` to stop.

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

**3. Create the systemd unit file**

`/etc/systemd/system/dicom-broker.service`:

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

**Logs** are written to the path configured under `[log] file` in `config.toml`.
If no file is configured, output goes to stdout (visible when running interactively).
