# 2 — Constraints

## Technical Constraints

| Constraint | Rationale |
|---|---|
| Rust stable toolchain | Memory safety without GC; single statically-linked binary |
| No OpenSSL dependency | Use `rustls` for TLS everywhere to avoid dynamic linking and version conflicts |
| SQLite via bundled feature | Self-contained archive; no separate database process |
| Tokio async runtime | DIMSE and HTTP handlers share one thread pool; blocking DIMSE I/O isolated via `spawn_blocking` / `block_in_place` |
| `dicom-rs` crate family (`0.9`) | Only mature Rust DICOM implementation; API quirks are worked around in-process |
| Single config file | All deployment parameters in `config.toml`; no environment-variable sprawl |

## Organisational Constraints

| Constraint | Rationale |
|---|---|
| Open source | Community transparency; no proprietary dependencies |
| Runs on Linux and Windows | Covers the two dominant server OS targets in clinical IT |
| No PHI in logs | DICOM data may contain patient information; log at attribute-tag level only |
