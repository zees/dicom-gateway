# Recommendations

This section consolidates the findings into a prioritised work list. Priorities are assigned qualitatively:

- **P1** — Has a demonstrable adversarial impact today on a default deployment. Address before the next release.
- **P2** — Closes a meaningful class of risk; deferrable but should be on the near-term roadmap.
- **P3** — Hardening / hygiene. Worth doing, no urgent driver.

Each item points at the section that motivates it.

## P1 — Fix Soon

### 1. Validate FHIR Subscription endpoints against SSRF — [§5](05_findings_fhir.md)

At delivery time, resolve the endpoint host, refuse to connect if the resolved IP is loopback / link-local / metadata / RFC1918 / IPv6 ULA, and re-check on each connect to defeat DNS rebinding. Allow an explicit operator allow-list (e.g. `[fhir.subscriptions] allowed_endpoint_cidrs = […]`) for in-cluster delivery, but default-deny anything else. RTSEC refs: `S3`, `E16`.

### 2. Require `[auth]` to be explicitly disabled — [§3](03_findings_dimse.md), [§4](04_findings_dicomweb.md), [§5](05_findings_fhir.md)

Today, an absent `[auth]` section silently means *no authentication*. Change the loader so that `[auth]` must be present and explicitly set to `mode = "off"` (or equivalent) for the gateway to start without it; emit a startup warning naming the listeners that are unauthenticated. This converts a *secure-by-deployment-discipline* property into a *secure-by-default* one. RTSEC refs: `S4`, `S15`.

### 3. Document and ideally restrict the Windows service account — [§7](07_findings_platform.md)

LocalSystem is the default today. Update [INSTALL.md](../../INSTALL.md) to recommend `NetworkService` or a dedicated low-privilege service account, document the file ACL changes required, and consider making the installer prompt for an account rather than silently defaulting to LocalSystem. RTSEC refs: `E1`, `E14`.

### 4. Disable `RET<port>` auto-routing by default — [§3](03_findings_dimse.md)

The auto-routing path opens a plaintext C-STORE association to a destination chosen by the source IP and AE-title suffix. Gate it behind an explicit `[dimse_client] enable_ret_port_routing = true` config knob and document the trust assumption. The arc42 risk register already names the risk; this change shrinks the default attack surface. RTSEC refs: `S2`, `S18`, `T9`, `I2`.

## P2 — Near-term Hardening

### 5. Use constant-time comparison for token-hash lookup — [§3](03_findings_dimse.md), [§7](07_findings_platform.md)

Replace the `==` comparison in `src/auth.rs::validate_token` with `subtle::ConstantTimeEq` (or equivalent). One-line change. Closes `S17`.

### 6. Allow secrets to be loaded from out-of-band paths — [§7](07_findings_platform.md)

Add `secret_key_file = "/run/secrets/dicom-gateway.key"` and equivalent knobs for the FHIR backend `client_secret` and any other plaintext credential. This lets deployments put secrets on a tmpfs-backed or vault-mounted path so they do not live in the main `config.toml`. Closes `I3` for hardened deployments.

### 7. Add inbound request and association limits — [§3](03_findings_dimse.md), [§4](04_findings_dicomweb.md)

**Partly implemented.** The DIMSE SCP now enforces a per-source-IP association cap (`max_associations_per_peer`) and an inactivity timeout (`idle_timeout_secs`); the DICOMWeb frontend now enforces global and per-source-IP request concurrency caps (`max_concurrent_requests`, `max_concurrent_requests_per_client`), shedding excess with `503` + `Retry-After` rather than queueing.

Backend pools are bounded too: the DICOMWeb retrieve pool divides itself between the retrieves in flight, so one large retrieve cannot queue its whole workload ahead of the next caller's first request, and both backend pools fail an acquire after `acquire_timeout_secs` rather than blocking indefinitely.

Still outstanding for `D3` / `D12`:

- **Per-AE rate limiting.** All current caps bound concurrency, not request rate, so a peer churning short-lived associations or requests stays under them.
- **A configurable `max_request_size` on the HTTP frontends.** Request bodies are still unbounded.
- **Identity-keyed rather than IP-keyed limits**, so AEs sharing a proxy do not share a budget.

### 8. Emit DICOM Audit Trail (or equivalent) for gateway-mediated operations — [§3](03_findings_dimse.md), [§4](04_findings_dicomweb.md)

Implement an optional ATNA-style audit emitter for association establishment, C-STORE / STOW-RS ingest, C-MOVE / SEND-RS dispatch, and DICOM object overwrites in the archive. Operators who need a regulator-presentable audit trail can then point the gateway at their SIEM. Closes `R3`, `R5`, `R7` for deployments that opt in.

### 9. Log and rate-limit DICOM-object overwrites in the local archive — [§6](06_findings_archive.md)

When the archive replaces an existing SOP UID, log the previous ingress timestamp, source AE, and new source at `warn`. Optionally refuse the overwrite unless an `allow_overwrite = true` flag is set per-archive. Closes `R5`, `T1`.

### 10. Subscription retry / quarantine policy — [§5](05_findings_fhir.md)

Bound retries per subscription; after N consecutive failures, quarantine the subscription (keep it in the DB but stop attempting delivery) and require an operator action to re-enable. Closes `D11`, `D12` for the subscription delivery loop.

## P3 — Hygiene

### 11. Add fuzz targets for the patched DIMSE PDU reader — [§3](03_findings_dimse.md)

`cargo fuzz` against `dicom-ul-patched/src/pdu/reader.rs` with a representative malformed-PDU corpus, run on CI. Catches the class of parser bugs that the RTSEC dictionary calls out as a recurring source of DICOM-toolkit CVEs. Closes `E4` proactively, `D13` reactively.

### 12. Track upstream `dicom-ul` and rebase the patch — [§3](03_findings_dimse.md)

Open a tracking issue for upstream `dicom-ul` releases. Re-evaluate the fork's necessity when upstream lands the equivalent role-negotiation fix. Closes the `T18` / `I19` aspect of carrying a patched dependency.

### 13. Explicitly set archive and config file modes during install — [§6](06_findings_archive.md), [§7](07_findings_platform.md)

Update `install-service.sh` and `install-service.ps1` to chmod / icacls the archive directory and `config.toml` to the documented ownership and mode. Removes the umask dependency on `I1`, `I3`.

### 14. Negative-case error-response tests — [§4](04_findings_dicomweb.md)

Add a small suite that drives each HTTP frontend with malformed input and asserts that the response body contains no filesystem paths, SQL fragments, or stack traces. Prevents regression on `I12`.

### 15. Document operator deployment guidance for encryption-at-rest — [§6](06_findings_archive.md)

Add a short section to [INSTALL.md](../../INSTALL.md) recommending full-disk or filesystem-level encryption for the host that runs the local archive, and noting that backups inherit the same PHI sensitivity as the live data. Closes `I21` at the documentation level.

### 16. Optional mTLS on the HTTP frontend — [§4](04_findings_dicomweb.md)

> **Implemented** (plan 13) — as flat `[frontend]` keys rather than the suggested `[frontend.tls]` sub-table, matching the existing `tls_*` key convention: `frontend.tls_client_ca` plus per-listener modes `tls_client_auth_dimse` / `tls_client_auth_dicomweb` (`off`/`optional`/`required`), covering the DIMSE SCP as well as the HTTP listeners. Fails closed on misconfiguration.

Accept a `[frontend.tls] client_ca = "/path/to/ca.pem"` knob that turns on client-certificate authentication for the HTTP listeners, layered on top of (or instead of) `[auth]`. For deployments that already operate a device PKI this is the strongest available identity binding for the gateway's HTTP surfaces.

## Summary

The findings cluster into three coherent themes:

1. **Make security defaults explicit.** Items 2, 3, 4, 13 — push opt-in security toward opt-out.
2. **Close the SSRF and audit gaps.** Items 1, 8, 9, 10 — the gateway holds a network position and serves PHI; the controls around how it acts on user input and what it records of that action should reflect that.
3. **Reduce the trust placed in the parser and in operator vigilance.** Items 6, 11, 12 — defence in depth around the components most likely to fail in surprising ways.

---

[← Findings — Platform](07_findings_platform.md) | [Back to Index](index.md)
