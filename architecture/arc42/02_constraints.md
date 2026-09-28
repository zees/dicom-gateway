# 2 — Constraints

## Technical Constraints

| Constraint | Rationale |
|---|---|
| Rust stable toolchain, edition 2024 (`rust-toolchain.toml`) | Memory safety without GC; self-contained binaries |
| No OpenSSL dependency | `rustls` (aws-lc-rs crypto provider) for TLS everywhere, to avoid dynamic linking and version conflicts |
| SQLite via `rusqlite` `bundled` feature | Self-contained archive; no separate database process |
| Tokio multi-thread runtime | HTTP handlers and backend dispatch are async; the synchronous DIMSE I/O (`dicom-ul`) and SQLite are isolated with `spawn_blocking` / `block_in_place` or on dedicated threads |
| `dicom-rs` crate family, `0.10` | The only mature Rust DICOM implementation. API quirks are worked around in-process, e.g. `dicom-ul` numbering presentation contexts past 128 without a check, or `user_variables` holding the A-ASSOCIATE-AC rather than the RQ. It cannot encode JPEG Lossless, which limits transcoding (plan 24). |
| One config file per instance | Every deployment parameter lives in one `.toml`; the file stem is the instance name; no environment-variable sprawl |
| Two binaries from one crate | `dicom-gateway` (service/CLI, with the browser admin UI in-process) and `dicom-gateway-tray` (egui tray app). The tray links the library, not the service. |

## Organisational Constraints

| Constraint | Rationale |
|---|---|
| Open source | Community transparency; no proprietary dependencies |
| Runs on Linux and Windows | Covers the two dominant server OS targets in clinical IT. Day-to-day development and verification happen on Linux; the Windows-specific code (SCM, named pipes, tray elevation) is cross-compiled and sees less testing (see [§11](11_risks_and_technical_debt.md)). |
| No PHI in logs | DICOM data contains patient information; log UIDs, tags, AE titles and counts, never attribute values |
| Standards-first | Behaviour follows PS3.4 / PS3.7 / PS3.15 / PS3.18 and FHIR R4. Non-standard extensions (DELETE, `/changes`) are opt-in, labelled as non-standard and documented in the conformance statement (`doc/dcs/`). |
| Small team | Features are planned in numbered plan documents (`src/doc/plan-NN-*.md`) before being built; this arc42 summarises their architectural consequences |
