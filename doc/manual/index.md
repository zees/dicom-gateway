# dicom-gateway — User Manual

A configurable DICOM gateway written in Rust that bridges DIMSE and DICOMWeb transports, with optional TLS on all endpoints. It runs as a Windows Service or Linux systemd service and exposes a terminal UI for live monitoring.

## Contents

1. [Getting Started](01_getting_started.md) — build, install, first run
2. [Concepts](02_concepts.md) — architecture overview, frontend/backend model
3. [Configuration Reference](03_configuration_reference.md) — complete TOML key reference
4. [Authentication](04_authentication.md) — JWT Bearer token setup and client management
5. [TLS](05_tls.md) — certificate setup for DIMSE-TLS and HTTPS
6. [Operations](06_operations.md) — logging, monitoring TUI, service management
7. [Performance Tab](07_performance_tab.md) — every column of the browser UI's performance tables explained
8. [SOP Classes Tab](08_sop_classes_tab.md) — learned classes, recoveries, and classes peers could not use
9. [Use Cases](use_cases/index.md) — six annotated deployment scenarios with full configs

---

## Quick orientation

The gateway converts between DICOM protocols on the fly. Pick a **frontend** (how clients connect to the gateway) and a **backend** (where the gateway forwards requests). Every frontend works with every backend.

| Frontend | Protocols |
|---|---|
| DIMSE SCP | C-FIND, C-GET, C-MOVE, C-STORE, C-ECHO |
| DICOMWeb HTTP/HTTPS | QIDO-RS, WADO-RS, STOW-RS, SEND-RS |
| Both simultaneously | Only with the Local Archive backend |

| Backend | Protocols |
|---|---|
| DICOMWeb | QIDO-RS, WADO-RS, STOW-RS |
| DIMSE SCU | C-FIND, C-GET or C-MOVE, C-STORE |
| Local Archive | SQLite + filesystem |

---

## Configuration

The gateway is configured via a TOML file (`config.toml` by default).

```bash
dicom-gateway --config /etc/dicom-gateway/config.toml run
```

The **Config GUI** application (`dicom-gateway-config`) provides a graphical editor for the TOML file. See [Configuration Reference](03_configuration_reference.md) for the complete key reference and [the Config GUI section](03_configuration_reference.md#config-gui) for build instructions.
