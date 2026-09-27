# Findings — Platform, Auth, Configuration, Deployment

This section consolidates the threats that cut across the frontends and backends and instead live at the platform layer: how authentication is configured, how secrets are stored, how the service runs, and what the logs contain. None of these are specific to one transport; all of them set the upper bound on what the per-transport controls can achieve.

## STRIDE Profile

| STRIDE | Dictionary refs | Manifestation in the gateway |
|---|---|---|
| Spoofing | `S14`, `S15`, `S17` | `secret_key` and any backend `client_secret` are stored in plaintext in `config.toml`. A read of the config file is equivalent to forging valid JWTs or to authenticating as the gateway to its FHIR backend. |
| Tampering | `T2`, `T7`, `T16` | The same `config.toml` defines every security control. Write access to it is equivalent to disabling auth, redirecting backends, or substituting CAs. There is no signature, integrity tag, or change log on the configuration. |
| Repudiation | `R4`, `R7` | The gateway does not journal configuration changes — restarts pick up whatever the file currently says. There is no per-operator audit trail; on Windows the LocalSystem service account is the single principal. |
| Information Disclosure | `I3`, `I5`, `I11`, `I20` | Logs go to stderr and (by default) to a timestamped file under `logs/`. The arc42 crosscutting chapter states that PHI is not logged — only DICOM tags, UIDs, and counts — which is supported by spot-checks of the codebase. Bearer tokens travel in HTTP headers, which are not normally logged, but there is no explicit redaction middleware. |
| Denial of Service | `D1`, `D7`, `D11` | The gateway is a single process per host. Configuration changes require a restart, which is itself a brief outage. Resource limits on file descriptors, memory, and threads come from the OS, not from the gateway. |
| Elevation of Privilege | `E1`, `E11`, `E14` | On Windows, the service installer registers the gateway with `account_name: None`, which resolves to **LocalSystem**. On Linux, the documented install creates a dedicated `dicom-gateway` system user. Any code-execution vulnerability in the gateway process inherits whichever of these the deployment uses. |

## Details

### `secret_key` and other secrets are plaintext in `config.toml`

The `[auth]` section holds `secret_key` (32 bytes hex, the JWT-signing key the admin UI uses to issue tokens) as a plaintext string. Per-client `token_hash` values are stored as SHA-256 hex, so the *Bearer tokens themselves* are not stored — but `secret_key` is sufficient to mint new tokens. Any other secret material that ends up in configuration (a `client_secret` for the FHIR OAuth path, TLS key passphrases if any) follows the same disk-readable pattern.

For STRIDE this is the worst-case combination of `S14` (Configuration source spoofing — a write to the config file is a write to the security policy), `S15` (Credential spoofing — a read of the config file is sufficient to forge credentials), and `I3` (Configuration and credential disclosure).

The mitigation in a typical hardened deployment is to restrict the file's permissions to the service user only (0600 on POSIX; remove inheritable ACL entries on Windows) and to keep the file out of any backup that leaves the host unencrypted. A more invasive mitigation — pulling secrets from a vault or environment-injected secret store at startup — would require a small refactor of the config loader.

### Configuration file path resolution

The gateway reads its configuration from the path given as `--config` on the command line (default `config.toml` in the working directory). On Windows, `install-service.ps1` registers the absolute path as part of the service launch arguments. On Linux, the systemd unit references `/etc/dicom-gateway/config.toml` by convention.

There is no built-in support for splitting secrets out of the main file (e.g., `[auth] secret_key_file = "/run/secrets/dicom-gateway.key"`). Adding such a knob would let operators put secrets in a tmpfs-backed location managed by `systemd-creds`, Docker secrets, or equivalent — a small improvement against `I3`.

### Token comparison is not constant-time

(Repeated from [§3](03_findings_dimse.md) because it applies platform-wide.) `src/auth.rs::validate_token` iterates `[auth.clients]` and compares each `token_hash` with `==`. Tokens are 256-bit high-entropy material so the timing window is small, but `subtle::ConstantTimeEq` or equivalent would close `S17` properly and would be a one-line change.

### JWT algorithm pinning

`src/auth.rs` uses `jsonwebtoken::Header::default()` (HS256) for token generation. The validation path is hash-based, not JWT-validation-based, so the classic `alg: none` family of JWT pitfalls does not apply here — tokens are opaque to the gateway, with only their SHA-256 being load-bearing. This is, in effect, a safer choice than verifying JWTs in the request path would have been.

### Logging

The gateway uses `tracing` throughout. By documented convention (arc42 crosscutting concepts), PHI is not logged: only DICOM tags, UIDs, and counts. Spot-checks of `src/push.rs`, `src/dimse/`, `src/dicomweb/`, and `src/fhir/` are consistent with that policy.

What the log *does* contain is enough to drive operations:

- Association lifecycle (peer, AE, status code).
- Request method, route, status, latency.
- Backend dispatch decisions.
- Errors with sufficient context to investigate.

The log file path is configurable in `[log]`. File mode is umask-dependent — the same caveat as for the archive directory ([§6](06_findings_archive.md)). For high-assurance deployments where the operator wants the file to be readable only by the service user, that should be enforced by the install scripts rather than relied on from defaults.

There is no token-redaction middleware. Bearer tokens travel in HTTP headers and are not part of the structured fields emitted by `tracing`, so they should not appear in logs in normal operation, but a future logging change that captures request headers must explicitly exclude `Authorization`.

### Service installation

On **Windows**, `install-service.ps1` and `src/service.rs::install` register the gateway under the name `DicomGateway` with `account_name: None`, which Windows interprets as **LocalSystem**. This is the most-privileged local account on the host. A code-execution vulnerability in the gateway process — for example via the `dicom-ul-patched` parser ([§3](03_findings_dimse.md)) — would run as SYSTEM. Operators who can use a less-privileged service account (`NetworkService`, or a domain service account with minimal local rights) should configure that explicitly; the installer should at minimum document the LocalSystem default prominently.

On **Linux**, the [INSTALL.md](../../INSTALL.md) procedure creates a dedicated `dicom-gateway` system user and runs the systemd unit as that user. This is the right default. The remaining concern is the ownership and mode of `/etc/dicom-gateway/config.toml` and of the archive directory — both should be `chown root:dicom-gateway`, mode `0640` for the config and `0750` for the archive, with the gateway user as the owner-or-group depending on whether the gateway needs to write the file. The install documentation should call this out explicitly.

### Dependency posture

The gateway's security depends on a small set of upstream crates:

- `rustls` for TLS, with `aws-lc-rs` underneath — both actively maintained, both with established disclosure processes.
- `axum` and `tower-http` for the HTTP frontend — well-trodden, frequent releases.
- `reqwest` for outbound HTTP — wraps `hyper` / `rustls`.
- `rusqlite` (bundled SQLite) for the archive — bundled SQLite means the gateway's SQLite version is pinned at compile time.
- `jsonwebtoken`, `sha2`, `rand` for credential primitives.
- `dicom-*` crates for DICOM object handling, plus the vendored `dicom-ul-patched`.

For `T18` / `I19` / `E4`, the relevant operational practice is: (a) run `cargo audit` (or equivalent) in CI, (b) rebuild and re-release on advisories to the listed crates, (c) track upstream `dicom-ul` releases and rebase the patch. None of these is unusual for a Rust service; the analysis flags them so they are part of the explicit security posture rather than left implicit.

---

[← Findings — Local Archive](06_findings_archive.md) | Next: [Recommendations →](08_recommendations.md)
