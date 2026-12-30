# Getting Started

## Prerequisites

- Rust stable toolchain — install from <https://rustup.rs>
- On Linux: `libgl-dev`, `libwayland-dev`, `libx11-dev`, `libxkbcommon-dev`, `pkg-config`

---

## Building

### Gateway binary

```bash
cargo build --release
```

The binary is at `target/release/dicom-gateway` (Linux) or `target\release\dicom-gateway.exe` (Windows).

### Tray application

The same `cargo build --release` also builds the tray application, at `target/release/dicom-gateway-tray` (Linux) or `target\release\dicom-gateway-tray.exe` (Windows). It manages every instance in a folder: install, start and stop, logs, **Edit** to open a configuration in a text editor, and **Certificate** to create self-signed certificates. The Linux packages listed under Prerequisites are for the tray.

---

## Creating the first instance with the tray

The quickest way to a running instance is the tray's New-instance dialog. Put `dicom-gateway` and `dicom-gateway-tray` in a folder of their own and start the tray there (or pass the folder: `dicom-gateway-tray --new <folder>`). In an empty folder the window offers **Create the first instance…**. Otherwise use **New instance…** in the window header or in the tray menu.

The dialog asks only for what has no usable default:

| Role | Asks for |
|---|---|
| **Archive** | archive folder (**Browse…** or type a path; relative paths are relative to the folder) |
| **DIMSE -> DICOMweb gateway** | the DICOMweb server's base URL |
| **DICOMweb -> DIMSE gateway** | the PACS AE title, host and port |

Every role also asks for a name (it becomes `<name>.toml` and the service name), an AE title and the ports. All fields come prefilled. The ports are the first free ones from 11112, 8080 and 8443, skipping ports other configurations in the folder claim and ports in use on this machine. Problems that would stop the instance from starting are shown in red under their field and block **Create**. Examples are a port another instance uses, an archive folder that overlaps another instance's, and a service of the same name installed for a file in another folder. Warnings, such as a port held by another program, are shown in orange and do not block.

**Create & start** writes the file, installs and starts the service (one UAC or polkit prompt for system scope), waits until the web UI answers and opens it in the browser. **Create only** writes the file and stops there. The file switches on the web UI on `127.0.0.1` only, so it needs no certificate and no account. The optional **Web UI account** adds a login. Without one, anyone logged in to the machine can open the UI. Everything else is configured in the web UI. See [Operations](06_operations.md#new-instance-from-the-tray) for what happens when a step fails.

On a server without a desktop, write the file by hand instead: see [Minimal configuration example](#minimal-configuration-example).

---

## Running interactively

```bash
dicom-gateway --config config.toml run
```

Press `Ctrl-C` to stop. The terminal UI shows live associations, transfer counters, and a log tail. See [Operations](06_operations.md) for details.

### Editing the configuration in the browser

Once the instance runs, most of the configuration can be edited in its browser admin UI. Turn the UI on in the file first, with a port no other instance in the folder uses:

```toml
[admin]
enabled = true
bind_addr = "127.0.0.1:8443"
```

Restart the instance and open the URL the startup log prints, or use the tray's **Web UI** button. The **Configuration** page edits everything except `[admin]` and `[observe]`. To reach the UI from another machine, it needs a certificate and an account: create the certificate with the tray's **Certificate → Admin UI…** and the account with `dicom-gateway admin passwd <name>`. See [Operations](06_operations.md#browser-ui) for the details.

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

**3. Create the systemd unit file** at `/etc/systemd/system/dicom-gateway.service`

```ini
[Unit]
Description=DICOM gateway service
After=network.target

[Service]
Type=simple
ExecStart=/usr/local/bin/dicom-gateway --config /etc/dicom-gateway/config.toml run
Restart=on-failure
RestartSec=5
User=dicom-gateway
Group=dicom-gateway
KillSignal=SIGINT
# The gateway limits its own stop; see "What a stop or restart waits for" in Operations.
TimeoutStopSec=infinity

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

**Automatic restart (recovery)**

The service registers recovery actions with the SCM, the Windows counterpart of `Restart=on-failure` above:

| Setting | Value |
|---|---|
| First / second / subsequent failure | Restart after 5 s / 10 s / 30 s |
| Reset failure count after | 1 day |
| Enable actions for stops with errors | On |

The SCM restarts the service after a crash, after a start that fails (for example a configuration edited by hand into an invalid state; the log says why, and the SCM retries every 30 s until the file is fixed), and after a **configuration change**: when `config.toml` changes, whether saved from the admin web UI or edited by hand, the service stops with service-specific exit code 3 and the SCM starts it again with the new configuration. Event Viewer → System shows this as event 7024 (service-specific error 3), followed by 7036. A stop requested through `stop`, `services.msc`, or the tray is not restarted.

The actions are set at install time and again by the service each time it starts, so an existing installation picks them up after the executable is replaced, without a reinstall. To inspect them:

```cmd
sc.exe qfailure "DicomGateway$<instance>"
sc.exe qfailureflag "DicomGateway$<instance>"
```

Logs are written to the path configured under `[log] file` in `config.toml`. If no file path is configured, output goes to stdout (visible when running interactively).

---

## Minimal configuration example

The following config starts the gateway with a DIMSE SCP frontend forwarding to a DICOMWeb backend:

```toml
[frontend]
mode = "dimse"

[backend]
mode = "dicom_web"

[frontend.scp]
ae_title = "GATEWAY"
host = "0.0.0.0"
port = 11112

[dicomweb]
base_url = "https://pacs.example.org/wado"

[log]
level = "info"
```

See the [Use Cases](use_cases/index.md) chapter for complete deployment examples.
