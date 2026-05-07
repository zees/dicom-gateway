# Operations

## Terminal UI

When the broker runs interactively (`dicom-broker --config config.toml run`), it displays a live terminal UI (TUI) built with ratatui.

![Broker TUI](images/broker_tui.png)

The TUI shows:

- **Active DIMSE associations** — peer AE title, peer IP, current command
- **Activity counters** — HTTP requests, SCU connections, DICOMWeb backend calls, archive operations
- **Transfer log** — last 200 incoming and outgoing instances (study/series/SOP UIDs, transfer syntax)
- **Log tail** — last 1000 log lines with timestamp and level

The TUI refreshes every 2 seconds. Press `Ctrl-C` to stop the broker.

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
file  = "/var/log/dicom-broker/dicom-broker.log"
```

Set `file = true` to auto-generate a timestamped filename (`logs/<date>_<time>_<config_name>.log`) on each startup.

### systemd journal (Linux)

When running as a systemd service without a `log.file`, all output goes to the journal:

```bash
journalctl -u dicom-broker -f              # follow live
journalctl -u dicom-broker --since today   # today's entries
journalctl -u dicom-broker -p err          # errors only
```

---

## Service management

### Linux (systemd)

```bash
sudo systemctl start   dicom-broker
sudo systemctl stop    dicom-broker
sudo systemctl restart dicom-broker
sudo systemctl status  dicom-broker
sudo systemctl enable  dicom-broker   # start on boot
sudo systemctl disable dicom-broker
```

### Windows (Service Control Manager)

All commands require an elevated command prompt.

```cmd
dicom-broker.exe start
dicom-broker.exe stop
dicom-broker.exe install    # register the service
dicom-broker.exe uninstall  # remove the service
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

1. Stop the broker service.
2. Replace the binary.
3. Verify configuration compatibility (check the release notes for any TOML key changes).
4. Start the broker service.

No database migrations are required — the SQLite schema is created automatically on first start and extended non-destructively on upgrades.
