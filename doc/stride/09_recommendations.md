# Recommendations

This section consolidates the findings into a prioritised work list. Priorities are assigned qualitatively:

- **P1** — Has a demonstrable adversarial impact today on a default deployment. Address before the next release.
- **P2** — Closes a meaningful class of risk; deferrable but should be on the near-term roadmap.
- **P3** — Hardening / hygiene. Worth doing, no urgent driver.

Each item points at the section that motivates it. Item numbers are stable — the arc42 risk register refers to them — so items added in the September 2026 revision are numbered from 17 and placed under their priority. Status as of 2026-09-29.

## Status at a Glance

| # | Item | Priority | Status |
|---|---|---|---|
| 1 | SSRF check on FHIR Subscription endpoints | P1 | Open |
| 2 | Require `[auth]` to be explicitly disabled | P1 | Open |
| 3 | Low-privilege service account | P1 | Open |
| 4 | Opt-in switch for `RET<port>` routing | P1 | Open |
| 17 | `Host` check on a loopback admin UI | P1 | Open — new |
| 18 | SSRF check on SEND-RS and archive-browser send | P1 | Switch done (`disabled_services`); SSRF check open |
| 5 | Constant-time token-hash comparison | P2 | Open |
| 6 | Secrets from out-of-band files | P2 | Open |
| 7 | Inbound request and association limits | P2 | Concurrency caps done; size and rate limits open (plan 18) |
| 8 | Audit trail | P2 | **Implemented** (plans 43, 44), opt-in |
| 9 | Log archive overwrites | P2 | Partly covered by the change log |
| 10 | Subscription retry, quarantine and timeout | P2 | Open |
| 19 | Refuse a non-loopback archive browser without a waiver | P2 | Open — new |
| 20 | Per-token permissions | P2 | Open — new |
| 11 | Fuzz targets for the parsers | P3 | Open |
| 12 | Track upstream `dicom-ul` | P3 | **Resolved** — fork removed |
| 13 | Set file modes at install | P3 | Open |
| 14 | Negative-case error-response tests | P3 | Open |
| 15 | Encryption-at-rest guidance | P3 | Open |
| 16 | Optional mTLS on the frontends | P3 | **Implemented** |
| 21 | systemd sandboxing directives | P3 | Open — new |
| 22 | Gateway CA key out of the configuration folder | P3 | Open — new |
| 23 | Authenticate the backend token API | P3 | Open — new (plan 40) |

## P1 — Fix Soon

### 1. Validate FHIR Subscription endpoints against SSRF — [§5](05_findings_fhir.md)

At delivery time, resolve the endpoint host, refuse to connect if the resolved IP is loopback / link-local / metadata / RFC1918 / IPv6 ULA, and re-check on each connect to defeat DNS rebinding. Allow an explicit operator allow-list (e.g. `[fhir.subscriptions] allowed_endpoint_cidrs = […]`) for in-cluster delivery, but default-deny anything else. The same check serves item 18 and should be one shared function. RTSEC refs: `S3`, `E16`.

### 2. Require `[auth]` to be explicitly disabled — [§3](03_findings_dimse.md), [§4](04_findings_dicomweb.md), [§5](05_findings_fhir.md)

Today, an archive without an `[auth]` section silently means *no authentication*. Change the loader so that an archive needs either `[auth]` or an explicit `mode = "off"` (or equivalent) to start; emit a startup warning naming the listeners that are unauthenticated. This converts a *secure-by-deployment-discipline* property into a *secure-by-default* one.

In relay mode `[auth]` is not enforced at all. There the startup warning should say that the gateway is exactly as open as its upstream, and that a backend `auth_token` is handed to anonymous callers. RTSEC refs: `S4`, `S15`.

### 3. Document and ideally restrict the service account — [§7](07_findings_platform.md)

On Windows the service always runs as LocalSystem, and `service install` refuses `--user`. Support `NetworkService` or a named low-privilege account, with the ACL changes on the deployment folder it needs, and document the LocalSystem default prominently until then.

On Linux the system-scope default is the invoking user. Recommend `--user` with a dedicated account in [INSTALL.md](../../INSTALL.md), as the manual's getting-started page already shows. RTSEC refs: `E1`, `E14`.

### 4. Disable `RET<port>` auto-routing by default — [§3](03_findings_dimse.md)

The auto-routing path opens a plaintext C-STORE association to the caller's own IP at a port taken from the AE title, bypassing `move_destinations`. Gate it behind an explicit `[frontend.scp] enable_ret_port_routing = true` knob and document the trust assumption. Until then, `disabled_services` can remove C-MOVE from the SCP where it is not needed. The arc42 risk register already names the risk; this change shrinks the default attack surface. RTSEC refs: `S2`, `S18`, `T9`, `I2`.

### 17. Check `Host` on a loopback admin UI — [§8](08_findings_management.md)

A loopback admin UI without accounts and without TLS can be driven by a DNS-rebinding web page: the page reads the embedded CSRF token from `/` and then rewrites the configuration. Apply the archive browser's rule to the admin listener: while it is bound to loopback, answer only requests whose `Host` is a loopback name. The helper already exists in `src/archive_browser/mod.rs` and can be shared. RTSEC refs: `S2`, `T2`, `E11`.

### 18. SSRF check on SEND-RS and archive-browser send — [§4](04_findings_dicomweb.md), [§8](08_findings_management.md)

SEND-RS and the archive browser's send both deliver PHI to an address supplied by the request. The agreed fix has two parts:

- **A switch.** Done: `disabled_services = ["send_rs"]` under `[frontend.dicomweb]` removes SEND-RS. It is still enabled by default.
- **An SSRF check on the destination.** Open. Use the same resolved-address check as item 1, with an operator allow-list — or, stricter, allow only configured `move_destinations`.

The archive-browser send should use the same check once the browser is reachable from anywhere but loopback (item 19). RTSEC refs: `S3`, `I1`, `I9`, `E16`.

## P2 — Near-term Hardening

### 5. Use constant-time comparison for token-hash lookup — [§3](03_findings_dimse.md), [§7](07_findings_platform.md)

Replace the `==` comparison in `src/auth.rs::validate_token` with a constant-time comparison. The admin UI's `constant_time_eq` can be reused. One-line change. Closes `S17`.

### 6. Allow secrets to be loaded from out-of-band paths — [§7](07_findings_platform.md)

Add `secret_key_file = "/run/secrets/dicom-gateway.key"` and equivalent knobs for backend `auth_token`s, the FHIR backend `client_secret` and any other plaintext credential. This lets deployments put secrets on a tmpfs-backed or vault-mounted path so they do not live in the main `config.toml`. The admin UI editor would need to leave those keys alone. Closes `I3` for hardened deployments.

### 7. Add inbound request and association limits — [§3](03_findings_dimse.md), [§4](04_findings_dicomweb.md)

**Partly implemented.** The DIMSE SCP enforces a per-source-IP association cap (`max_associations_per_peer`) and an inactivity timeout (`idle_timeout_secs`). The DICOMWeb frontend enforces global and per-source-IP request concurrency caps (`max_concurrent_requests`, `max_concurrent_requests_per_client`), shedding excess with `503` + `Retry-After` rather than queueing.

Backend pools are bounded too: the DICOMWeb retrieve pool divides itself between the retrieves in flight, so one large retrieve cannot queue its whole workload ahead of the next caller's first request, and both backend pools fail an acquire after `acquire_timeout_secs` rather than blocking indefinitely.

Still outstanding for `D3` / `D12` — plan 18 covers the first two:

- **A request-size limit on the HTTP frontends**, per part and in total, enforced while streaming. Today each STOW part is read whole into memory before the memory budget sees it.
- **Per-AE rate limiting.** All current caps bound concurrency, not request rate, so a peer churning short-lived associations or requests stays under them.
- **Identity-keyed rather than IP-keyed limits**, so AEs sharing a proxy do not share a budget.

### 8. Emit DICOM Audit Trail (or equivalent) for gateway-mediated operations — [§3](03_findings_dimse.md), [§4](04_findings_dicomweb.md)

> **Implemented** (plans 43 and 44, arc42 ADR-26 and ADR-27). The gateway is an IHE ATNA Secure Application. With `[atna.audit]` it sends PS3.15 A.5 audit messages over syslog TLS (or UDP) to an Audit Record Repository, through a disk spool; with `[atna.repository]` it keeps them in a hash-chained local database, searchable on the admin UI's Audit page. Stores, queries, retrieves, deletes, patient changes, pipeline changes, admin logins, configuration saves and refused connections are recorded, both legs of a relay in gateway mode. `[atna] enforce` refuses any configuration whose patient-data connections are not mutual TLS (ITI-19). The archive never overwrites a stored instance (ADR-22), so there is no overwrite event.
>
> This closes `R3`, `R5` and `R7` for deployments that send to an ARR outside the host. With only the local repository, the records are tamper-*evident*: whoever can write the host's files can rebuild them ([§8](08_findings_management.md#admin-ui-the-audit-repository)). It is off by default, and has not yet been run against a reference ARR. New residual risks: the spool and the repository are PHI at rest ([§7](07_findings_platform.md#audit-spool-and-the-arr-connection)), and audit events are dropped, not traffic stopped, when the queue or the spool is full.

Original recommendation: implement an optional ATNA-style audit emitter for association establishment, C-STORE / STOW-RS ingest, C-MOVE / SEND-RS dispatch, deletes, and DICOM object overwrites in the archive. Include admin UI configuration changes. Operators who need a regulator-presentable audit trail can then point the gateway at their SIEM. The change log and the admin UI's views are operational tools, not substitutes. Closes `R3`, `R5`, `R7` for deployments that opt in.

### 9. Log and rate-limit DICOM-object overwrites in the local archive — [§6](06_findings_archive.md)

When the archive replaces an existing SOP UID, log the previous ingress timestamp, source AE, and new source at `warn`. Optionally refuse the overwrite unless an `allow_overwrite = true` flag is set per-archive. The change log now shows a second store of the same instance, which is a partial signal, but it does not say who stored it and it is pruned. Closes `R5`, `T1`.

### 10. Subscription retry, quarantine and timeout — [§5](05_findings_fhir.md)

Give the delivery client a timeout — `reqwest::Client::new()` has none, so one silent endpoint stalls all deliveries. Bound retries per subscription. After N consecutive failures, quarantine the subscription (keep it in the DB but stop attempting delivery) and require an operator action to re-enable. Closes `D11`, `D12` for the subscription delivery loop.

### 19. Refuse a non-loopback archive browser without a waiver — [§8](08_findings_management.md)

Treat `browser_bind_addr` like `[admin] bind_addr`: refuse a non-loopback address unless an explicit `allow_network_without_login` style waiver is set. Better, before the browser is ever meant to be exposed, give it a login (the admin UI's accounts are the obvious choice) and restrict send to configured destinations. RTSEC refs: `I1`, `T1`, `S3`, `E16`.

### 20. Per-token permissions — [§4](04_findings_dicomweb.md)

Every `[auth.clients]` token can read, store, delete (with `allow_delete`) and SEND-RS. Add optional scopes per client (for example `read`, `store`, `delete`, `send`), so that a vendor who only needs to query cannot remove data or exfiltrate it. RTSEC refs: `E10`, `E11`.

## P3 — Hygiene

### 11. Add fuzz targets for the parsers on the trust boundary — [§3](03_findings_dimse.md), [§4](04_findings_dicomweb.md)

`cargo fuzz` targets for the DIMSE PDU reader (`dicom-ul`), the multipart STOW parser and the DICOM JSON parser, each with a representative malformed-input corpus, run on CI. Catches the class of parser bugs that the RTSEC dictionary calls out as a recurring source of DICOM-toolkit CVEs. Closes `E4` proactively, `D13` reactively.

### 12. Track upstream `dicom-ul` and rebase the patch — [§3](03_findings_dimse.md)

> **Resolved.** The vendored `dicom-ul-patched` fork was removed; the gateway depends on upstream `dicom-ul` 0.10. Upstream fixes now arrive with a rebuild. What remains is ordinary dependency hygiene ([§7](07_findings_platform.md)).

### 13. Explicitly set archive, log and config file modes during install — [§6](06_findings_archive.md), [§7](07_findings_platform.md)

Have `service install` (and the `install-service.*` scripts) set the ownership and mode of the archive directory, `logs/` and `config.toml` to the service account, or create them with explicit modes as the retrieve cache already does. Removes the umask dependency on `I1`, `I3`.

### 14. Negative-case error-response tests — [§4](04_findings_dicomweb.md)

Add a small suite that drives each HTTP frontend with malformed input and asserts that the response body contains no filesystem paths, SQL fragments, or stack traces. Prevents regression on `I12`.

### 15. Document operator deployment guidance for encryption-at-rest — [§6](06_findings_archive.md)

Add a short section to [INSTALL.md](../../INSTALL.md) recommending full-disk or filesystem-level encryption for the host that runs the local archive, and noting that backups inherit the same PHI sensitivity as the live data. The retrieve cache directory is in the same class. Closes `I21` at the documentation level.

### 16. Optional mTLS on the HTTP frontend — [§4](04_findings_dicomweb.md)

> **Implemented** (plan 13) — as flat `[frontend]` keys rather than the suggested `[frontend.tls]` sub-table, matching the existing `tls_*` key convention: `frontend.tls_client_ca` plus per-listener modes `tls_client_auth_dimse` / `tls_client_auth_dicomweb` (`off`/`optional`/`required`), covering the DIMSE SCP as well as the HTTP listeners. Fails closed on misconfiguration. The admin UI can additionally require a client certificate (`[admin] require_client_cert`), verified against its own `[admin] tls_client_ca`.
>
> Plan 31 added a gateway CA per instance that issues client certificates from the admin UI's Clients page, CRL revocation (`[frontend] tls_crl`) and identity binding of certificate CN, calling AE title and token subject (`[auth] bind_identity`). See [§8](08_findings_management.md#admin-ui-the-clients-page-and-the-gateway-ca).

### 21. Add systemd sandboxing to the generated unit — [§7](07_findings_platform.md)

The gateway's writable paths are known: the archive, the retrieve cache, `logs/`, and — when the admin UI may save — `config.toml` and the certificate directory. Add `NoNewPrivileges=yes`, `ProtectSystem=strict`, `ProtectHome=read-only` with `ReadWritePaths=` for those paths, and `PrivateTmp=yes` to the unit that `service install` writes. Limits `E1`, `E14` on Linux without changing the account.

### 22. Keep the gateway CA key out of the configuration folder — [§8](08_findings_management.md)

`pki/<instance>/ca.key` lets anyone who reads it mint client certificates the frontend trusts. Offer a `ca_key` path outside the folder that is backed up with the configuration, set an explicit owner-only ACL on Windows, and consider a passphrase or an external signer for installations that onboard rarely. Limits `S2`, `I5`.

### 23. Authenticate the backend token API — [§8](08_findings_management.md#admin-ui-the-backend-token-api)

`/api/backend/auth-token` (plan 40) takes no credential, by request, and is off by default. Where it is switched on, any local process can replace the backend's fallback token. Give it its own credential: a static API key, a client-certificate identity on the admin listener scoped to this endpoint, or a separate loopback-only listener. Until then, keep the admin listener on loopback with TLS, or behind `require_client_cert`. Limits `T2`, `D1`.

## Summary

The findings cluster into four themes:

1. **Make security defaults explicit.** Items 2, 3, 4, 13, 19, 21 — push opt-in security toward opt-out.
2. **Stop the gateway sending where a caller says.** Items 1, 18 — FHIR subscriptions, SEND-RS and the archive browser share one missing check, and it is the most exploitable gap in the product.
3. **Protect the operator surfaces.** Items 17, 19 — the admin UI and archive browser are powerful by design; their loopback defaults must hold up against a browser on the same host.
4. **Close the audit and authorisation gaps.** Items 8 (done), 9, 10, 20 — the gateway holds a network position and serves PHI; what a token may do and what the gateway records of it should reflect that.

Underneath sits the hygiene layer — secrets out of the config file, constant-time comparison, fuzzed parsers and tested error responses (items 5, 6, 11, 14).

---

[← Findings — Management Surfaces](08_findings_management.md) | [Back to Index](index.md)
