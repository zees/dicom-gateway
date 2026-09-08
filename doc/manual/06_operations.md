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
file  = true
#dir  = "/var/log/dicom-gateway"
```

`file = true` writes to `<dir>/<date>_<time>_<config_name>.log`, where `dir` defaults to a `logs` folder next to the config file. The config stem in the name is what lets several instances share one log directory.

### Rotation and retention

A new file is started on each startup **and** whenever the current one reaches `max_file_size`, so neither a service that restarts daily nor one that runs for months without a restart can produce an unbounded file:

```toml
[log]
max_file_size = "10MB"   # 0 disables size rolling
retain_days   = 30       # 0 keeps files forever
max_files     = 100      # 0 disables the cap
```

Rolled files simply carry a fresh timestamp — there is no `.1`/`.2` renaming — so the newest file is always the last one alphabetically. Old files are deleted at startup and after every rotation: first anything past `retain_days`, then anything beyond `max_files`. The file currently being written is never deleted. With the defaults an instance is capped at roughly 1 GB.

Both limits matter. `retain_days` alone does not bound disk usage, since a `debug`-level instance can roll many files a day, all of them inside the age window; `max_files` alone does not bound age on an instance that logs very little.

The tray application's per-instance **prune >30d** button applies the same age rule on demand — useful for instances that are stopped, or configured with `retain_days = 0`.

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
