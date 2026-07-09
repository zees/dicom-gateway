# Operations

## Terminal UI

When the gateway runs interactively (`dicom-gateway --config config.toml run`), it displays a live terminal UI (TUI) built with ratatui.

![Gateway TUI](images/gateway_tui.png)

The TUI shows:

- **Active DIMSE associations** — peer AE title, peer IP, current command
- **Activity counters** — HTTP requests, SCU connections, DICOMWeb backend calls, archive operations
- **Transfer log** — last 200 incoming and outgoing instances (study/series/SOP UIDs, transfer syntax)
- **Log tail** — last 1000 log lines with timestamp and level

The TUI refreshes every 2 seconds. Press `Ctrl-C` to stop the gateway.

> _**[Screenshot needed]** — TUI: active associations panel with a running C-MOVE operation and transfer counters._

---

## Logging

| `log.level` | Output |
|---|---|
| `trace` | All internal events including PDU-level detail |
| `debug` | Association lifecycle, DIMSE commands, HTTP requests |
| `info` | Normal operations: store/retrieve counts, errors |
| `warn` | Recoverable problems |
| `error` | Fatal or near-fatal errors only |

Log entries include timestamp, level, AE title, peer address, DIMSE command, and relevant UIDs.

### Log to file

```toml
[log]
level = "info"
file  = "/var/log/dicom-gateway/dicom-gateway.log"
```

Set `file = true` to auto-generate a timestamped filename (`logs/<date>_<time>_<config_name>.log`) on each startup.

### systemd journal (Linux)

When running as a systemd service without a `log.file`, all output goes to the journal:

```bash
journalctl -u dicom-gateway -f              # follow live
journalctl -u dicom-gateway --since today   # today's entries
journalctl -u dicom-gateway -p err          # errors only
```

---

## Service management

### Linux (systemd)

```bash
sudo systemctl start   dicom-gateway
sudo systemctl stop    dicom-gateway
sudo systemctl restart dicom-gateway
sudo systemctl status  dicom-gateway
sudo systemctl enable  dicom-gateway   # start on boot
sudo systemctl disable dicom-gateway
```

### Windows (Service Control Manager)

All commands require an elevated command prompt.

```cmd
dicom-gateway.exe start
dicom-gateway.exe stop
dicom-gateway.exe install    # register the service
dicom-gateway.exe uninstall  # remove the service
```

Alternatively use `services.msc` or PowerShell's `Start-Service` / `Stop-Service`.

---

## Health check

The DICOMWeb frontend exposes a `/health` endpoint (relative to the configured `path`):

```
GET http://localhost:8080/dicomweb/health
```

Returns `200 OK` with a JSON status object when the backend is reachable, or `503 Service Unavailable` when the backend echo fails. Useful for load-balancer health probes.

---

## Upgrading

1. Stop the gateway service.
2. Replace the binary.
3. Verify configuration compatibility (check the release notes for any TOML key changes).
4. Start the gateway service.

No database migrations are required — the SQLite schema is created automatically on first start and extended non-destructively on upgrades.
