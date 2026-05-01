# dicom-broker

A configurable DICOM broker written in Rust, bridging DIMSE and DICOMWeb transports.
Designed to run as a Windows Service or a Linux systemd service.

## Features

### Frontends (inbound)

| Frontend | Protocol | TLS |
|---|---|---|
| DIMSE SCP | C-FIND, C-GET, C-MOVE, C-STORE, C-ECHO | DICOM-TLS (PS3.15) |
| DICOMWeb HTTP | QIDO-RS, WADO-RS, STOW-RS | HTTPS |

For the "Local Archive" backend, both frontends can run simultaneously (`frontend.mode = "both"`) and share the same TLS certificate. See "Operation mapping" below.

### Backends (outbound)

| Backend | Protocol | TLS |
|---|---|---|
| DICOMWeb | QIDO-RS, WADO-RS, STOW-RS | HTTPS via URL scheme |
| DIMSE SCU | C-FIND, C-GET, C-STORE | DICOM-TLS (PS3.15) |
| Local Archive | SQLite + filesystem | — |

### Operation mapping

| Inbound | Outbound |
|---|---|
| C-FIND | QIDO-RS query / Local Archive lookup |
| C-GET | WADO-RS retrieve / Local Archive read |
| C-MOVE | WADO-RS / Local Archive read → C-STORE SCU to move destination |
| C-STORE | STOW-RS store / Local Archive write |
| C-ECHO | Check /health endpoint (fallback: make HEAD request) |
| QIDO-RS | C-FIND / Local Archive lookup |
| WADO-RS | C-GET or C-MOVE / Local Archive read |
| STOW-RS | C-STORE / Local Archive write |

---

## Architecture

- [Architecture overview](architecture/overview.md) — internal structure, BackendTrait, data flows, async/blocking boundary
- [Use cases](architecture/usecases.md) — six annotated deployment scenarios with config examples
- [Configuration reference](architecture/configuration.md) — all TOML keys, TLS options, C-MOVE destinations

---

## Configuration

The broker is configured via a TOML file (default: `config.toml`).
Run with `--config /path/to/config.toml`.

See [architecture/configuration.md](architecture/configuration.md) for the full key reference, TLS options, and C-MOVE destination setup.

---

## Building

Prerequisites: Rust toolchain (stable) — see <https://rustup.rs>.

```bash
cargo build --release
```

The resulting binary is at `target/release/dicom-broker` (Linux) or
`target\release\dicom-broker.exe` (Windows).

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

---

## Running interactively

On both platforms the broker can be run in the foreground without installing a service:

```bash
dicom-broker --config config.toml run
```

Press `Ctrl-C` to stop.

## Icon

[Icon by Freepik - Flaticon](https://www.flaticon.com/free-icons/cpu)
