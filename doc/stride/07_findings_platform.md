# Findings — Platform, Auth, Configuration, Deployment

This section consolidates the threats that cut across the frontends and backends and instead live at the platform layer: how authentication is configured, how secrets are stored, how the service runs, and what the logs contain. None of these are specific to one transport; all of them set the upper bound on what the per-transport controls can achieve. The listeners that manage the platform — admin UI, observe endpoint, archive browser — have their own section, [§8](08_findings_management.md).

## STRIDE Profile

| STRIDE | Dictionary refs | Manifestation in the gateway |
|---|---|---|
| Spoofing | `S14`, `S15`, `S17` | `secret_key`, backend `auth_token`s and any OAuth `client_secret` are stored in plaintext in `config.toml`. A read of the config file is equivalent to minting valid tokens or to authenticating as the gateway to its backends. Admin passwords are stored as argon2id hashes. |
| Tampering | `T2`, `T7`, `T16` | The same `config.toml` defines every security control. It can be written by anyone with file access, by the admin UI (`allow_config_write`, on by default), and by the tray's certificate dialog. On Linux a file watcher restarts the gateway on every change, so a write takes effect at once. There is no signature or integrity tag on the configuration. |
| Repudiation | `R4`, `R7` | Saves through the admin UI are logged with the operator's user name, and token issue/removal is logged. Direct edits of the file are not attributed to anyone, and the log itself is not tamper-evident. With the audit trail on, admin UI saves are also ATNA Security Alerts; the spool and the ARR connection are below. |
| Information Disclosure | `I3`, `I5`, `I11`, `I20` | Logs go to stderr and to rotating files under `logs/`. PHI is not logged — only DICOM tags, UIDs, and counts — which spot-checks support. The request log keeps only the `Authorization` scheme, never the token. Log files, config and archive are umask-dependent on Linux. |
| Denial of Service | `D1`, `D7`, `D11` | The gateway is a single process per host. A configuration change restarts it, which is a brief outage, and can be triggered from the admin UI. A problem in the `[admin]` section refuses only the admin listener, never the DICOM service. Resource limits on file descriptors, memory, and threads come from the OS. |
| Elevation of Privilege | `E1`, `E11`, `E14` | On Windows the service always runs as **LocalSystem** — `service install` refuses `--user` there. On Linux, `service install --scope system` runs the unit as the *invoking* user unless `--user` names another, and the unit carries no systemd sandboxing. Any code-execution vulnerability in the gateway process inherits that account. |

## Details

### `secret_key` and other secrets are plaintext in `config.toml`

The `[auth]` section holds `secret_key` (32 bytes hex, the JWT-signing key the admin UI uses to issue tokens) as a plaintext string. Per-client `token_hash` values are stored as SHA-256 hex, so the *Bearer tokens themselves* are not stored — but `secret_key` is sufficient to mint new tokens. Other secret material in the configuration follows the same disk-readable pattern: a backend's `auth_token`, a `client_secret` for the FHIR OAuth path, TLS key passphrases if any.

For STRIDE this is the worst-case combination of `S14` (Configuration source spoofing — a write to the config file is a write to the security policy), `S15` (Credential spoofing — a read of the config file is sufficient to forge credentials), and `I3` (Configuration and credential disclosure).

The mitigation in a typical hardened deployment is to restrict the file's permissions to the service user only (0600 on POSIX; remove inheritable ACL entries on Windows) and to keep the file out of any backup that leaves the host unencrypted. A more invasive mitigation — pulling secrets from a vault or environment-injected secret store at startup — would require a small refactor of the config loader.

Admin UI accounts are handled better: `[[admin.users]]` holds argon2id PHC strings produced by `dicom-gateway admin passwd`, so a read of the config file does not reveal operator passwords. The admin UI cannot edit `[admin]` or `[observe]`, so a compromised admin session cannot add accounts or widen the observe endpoint.

### Configuration file path resolution

The gateway reads its configuration from the path given as `--config` on the command line. `service install` registers the absolute path in the service definition, on both Windows and Linux.

There is no built-in support for splitting secrets out of the main file (e.g., `[auth] secret_key_file = "/run/secrets/dicom-gateway.key"`). Adding such a knob would let operators put secrets in a tmpfs-backed location managed by `systemd-creds`, Docker secrets, or equivalent — a small improvement against `I3`.

### Configuration writes and automatic restart

The configuration can now change without anyone logging on to the host:

- The **admin UI** writes `config.toml` through the shared `config_edit` library and can ask the service to restart. Both are on by default (`allow_config_write`, `allow_restart`) and can be switched off in `[admin]`.
- The **tray** certificate dialog writes certificate and key files and points the config at them.
- The **tray** New-instance dialog (plan 47) writes a new `<name>.toml` and creates its archive folder. It never overwrites a file. The file switches on the admin UI on `127.0.0.1` with `allow_config_write` at its default (on). When the operator gives an account, its password is written only as an argon2id hash, and the plaintext never reaches the disk. When no account is given, the UI runs without a login, and any local user can open it and rewrite the configuration (see "Admin UI without login is open to DNS rebinding" in [§8](08_findings_management.md)). The dialog says so next to the optional account fields, but does not require one.
- On **Linux**, a file watcher restarts the process whenever `config.toml` changes, whoever changed it. On Windows this restart does not yet work under the SCM (plan 27).

This moves `T2` / `T7` from "host access" to "admin UI access". An attacker who gets an admin session can switch off `[auth]`, point a backend at their own server, or add a CA, and the change is live within seconds. The admin UI's own controls ([§8](08_findings_management.md)) are therefore as important as the file permissions. Saves are logged with the operator's name, which gives `R4` a partial answer, but the log does not keep the previous configuration.

### Token comparison is not constant-time

(Repeated from [§3](03_findings_dimse.md) because it applies platform-wide.) `src/auth.rs::validate_token` iterates `[auth.clients]` and compares each `token_hash` with `==`. Tokens are 256-bit high-entropy material so the timing window is small, but `subtle::ConstantTimeEq` or equivalent would close `S17` properly and would be a one-line change. The admin UI already has a `constant_time_eq` helper that could be reused.

### JWT algorithm pinning

`src/auth.rs` uses `jsonwebtoken::Header::default()` (HS256) for token generation. The validation path is hash-based, not JWT-validation-based, so the classic `alg: none` family of JWT pitfalls does not apply here — tokens are opaque to the gateway, with only their SHA-256 being load-bearing. This is, in effect, a safer choice than verifying JWTs in the request path would have been. The flip side is that tokens never expire: revoking one means removing its client entry.

### Logging

The gateway uses `tracing` throughout. By documented convention (arc42 crosscutting concepts), PHI is not logged: only DICOM tags, UIDs, and counts. Spot-checks of `src/push.rs`, `src/dimse/`, `src/dicomweb/`, and `src/fhir/` are consistent with that policy.

What the log *does* contain is enough to drive operations:

- Association lifecycle (peer, AE, status code).
- Request method, route, status, latency.
- Backend dispatch decisions.
- Admin UI logins, configuration saves and token issue/removal, with the operator's name.
- Errors with sufficient context to investigate.

Log files rotate by size and are pruned by `retain_days` and `max_files`, so they no longer grow without bound (`D7`). The pruning also means evidence ages out: an operator who needs logs for an investigation must ship them elsewhere before they expire. The log directory's file mode is umask-dependent — the same caveat as for the archive directory ([§6](06_findings_archive.md)).

The HTTP request log records the `Authorization` scheme but never the token, and a test asserts it (`src/dicomweb/server/request_log.rs`). Any future logging change that captures request headers must keep that property. FHIR subscription endpoints are logged in full, and may carry tokens in their query string ([§5](05_findings_fhir.md)).

The log is not the audit trail. That is a separate path (next section), so the "no PHI in the log" rule still holds; audit messages carry PHI by design.

### Audit spool and the ARR connection

Plan 43 (arc42 ADR-26) adds an ATNA audit trail. With `[atna.audit]`, every audit message goes through a spool on disk to a remote Audit Record Repository.

- **The spool is PHI at rest.** `audit/<instance>-spool/` holds every unsent message: patient IDs and names, study UIDs, the full content of queries, and who did what. On Linux the spool folder is set to `0700`, like the repository's ([§8](08_findings_management.md#admin-ui-the-audit-repository)); on Windows its ACL is inherited from the configuration folder (`I1`, `I3`). With a receiver (plan 44 part B), the spool also holds every message received from other systems on its way to the remote ARR.
- **A new outbound path.** The gateway connects to `[atna.audit] host`. Over TLS (the default) the ARR is verified against `tls_ca_cert`, or the OS store when that is unset, and the gateway presents a client certificate: its own `tls_client_cert`, else the frontend's. A missing CA therefore trusts every public CA, so anyone with a publicly trusted certificate for that host name receives the audit stream (`I2`, `S2`). `[atna] enforce` requires `tls_ca_cert` and a client certificate.
- **UDP** (`transport = "udp"`) sends the messages in clear text and unauthenticated (`I2`). `enforce` refuses it.
- **Loss, not back-pressure.** When the in-memory queue (4096 events) or the spool (`spool_max_bytes`) is full, new events are dropped and counted, and the loss is itself recorded (Audit Recording Stopped). Clinical traffic is never slowed or refused for the audit trail's sake. An attacker who can flood the gateway, or keep the ARR unreachable long enough, can therefore create gaps, though not hide them (`R7`, `D1`).
- **Duplicates.** Delivery is at least once: after a broken connection, an ARR may receive a message twice.
- **Switching it off** is a configuration change any admin session can make; it is recorded as a Software Configuration alert before the restart ([§8](08_findings_management.md#admin-ui-the-audit-repository)).

### Service installation

On **Windows**, `service install --scope system` (`src/service_ctl/windows.rs`, `src/service.rs`) registers the gateway with `account_name: None`, which Windows interprets as **LocalSystem**, and refuses `--user`. LocalSystem is the most-privileged local account on the host. A code-execution vulnerability in the gateway process — for example in the `dicom-ul` PDU reader ([§3](03_findings_dimse.md)) or the DICOM JSON parser ([§4](04_findings_dicomweb.md)) — would run as SYSTEM. Supporting `NetworkService` or a dedicated low-privilege account would need the installer to set the account and the ACLs on the deployment folder.

On **Linux**, `service install --scope system` runs the unit as the *invoking* user (`SUDO_USER`, `PKEXEC_UID`, or `id -nu`), because the gateway runs in place and must write `logs/` and the archive inside the operator's deployment folder. `--user NAME` overrides that, and the manual still shows how to create a dedicated `dicom-gateway` system user. The default therefore gives the gateway process everything the operator's login account can do — typically more than a service needs, but less than root. The generated unit has no `NoNewPrivileges`, `ProtectSystem` or `ReadWritePaths`, all of which would be cheap to add for a process whose writable paths are known.

The ownership and mode of `config.toml`, the archive directory and the log directory should be restrictive in either case: `0640` for the config and `0750` for the archive and logs, owned by the service account. The install tooling does not set them.

### Dependency posture

The gateway's security depends on a small set of upstream crates:

- `rustls` for TLS, with `aws-lc-rs` underneath — both actively maintained, both with established disclosure processes.
- `axum`, `axum-server` and `tower-http` for the HTTP listeners — well-trodden, frequent releases.
- `reqwest` for outbound HTTP — wraps `hyper` / `rustls`.
- `rusqlite` (bundled SQLite) for the archive — bundled SQLite means the gateway's SQLite version is pinned at compile time.
- `jsonwebtoken`, `sha2`, `argon2`, `rand` for credential primitives.
- `dicom-*` crates 0.10 for DICOM object handling, including the upper-layer `dicom-ul`.

For `T18` / `I19` / `E4`, the relevant operational practice is: (a) run `cargo audit` (or equivalent) in CI, (b) rebuild and re-release on advisories to the listed crates, (c) treat `dicom-rs` minor-version upgrades as security-relevant and re-test them. With the vendored `dicom-ul` fork gone, upstream fixes now flow in on the next rebuild. None of this is unusual for a Rust service; the analysis flags it so it is part of the explicit security posture rather than left implicit.

---

[← Findings — Local Archive](06_findings_archive.md) | Next: [Findings — Management Surfaces →](08_findings_management.md)
