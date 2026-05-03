# dicom-broker

[![CI](https://git.christofschadt.de/IHE-RO-Tooling/dicom-broker/badges/workflows/ci.yaml/badge.svg)](https://git.christofschadt.de/IHE-RO-Tooling/dicom-broker/actions?workflow=ci.yaml)

[![Release Build](https://git.christofschadt.de/IHE-RO-Tooling/dicom-broker/badges/workflows/release.yaml/badge.svg)](https://git.christofschadt.de/IHE-RO-Tooling/dicom-broker/actions?workflow=release.yaml)

A configurable DICOM broker written in Rust, bridging DIMSE and DICOMWeb transports, including TLS handling.
Designed to run as a Windows Service or a Linux systemd service.

![DICOM Broker TUI](architecture/images/broker_tui.png)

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
- [arc42 documentation](architecture/arc42/index.md) — goals, constraints, building blocks, decisions, risks, glossary
- [Use cases](architecture/usecases.md) — six annotated deployment scenarios with config examples
- [Configuration reference](architecture/configuration.md) — all TOML keys, TLS options, C-MOVE destinations
- [OpenAPI specification](openapi.yaml) — DICOMweb HTTP frontend (QIDO-RS, WADO-RS, STOW-RS)

---

## Configuration

The broker is configured via a TOML file (default: `config.toml`).
Run with `--config /path/to/config.toml`.

See [architecture/configuration.md](architecture/configuration.md) for the full key reference, TLS options, and C-MOVE destination setup.

---

## Building & Installation

See [INSTALL.md](INSTALL.md) for build instructions, systemd and Windows Service setup, and how to run interactively.

## Authors

Original Author:

Christof Schadt (christof dot schadt at mailbox dot org)

## Icon

[Icon by Freepik - Flaticon](https://www.flaticon.com/free-icons/cpu)
