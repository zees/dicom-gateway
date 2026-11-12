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
9. [Onboarding Clients](09_clients.md) — one page issuing a client's token, certificate and move destination as one bundle
10. [Patients](10_patients.md) — correcting, merging and moving patients in the local archive, with undo
11. [Pipelines](11_pipelines.md) — scripts that change instances on their way to the backend, or create new ones (alpha)
12. [Audit Log](12_audit_log.md) — the gateway's own ATNA audit trail: what is recorded, who may read it, tamper evidence, retention
13. [Use Cases](use_cases/index.md) — seven annotated deployment scenarios with full configs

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

A running instance edits its own TOML file in the browser admin UI; the tray application opens the file in a text editor and creates certificates. See [Configuration Reference](03_configuration_reference.md) for the complete key reference and [Editing the configuration](03_configuration_reference.md#editing-the-configuration) for the three ways to change it.
