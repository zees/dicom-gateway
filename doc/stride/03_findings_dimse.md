# Findings — DIMSE Frontend and Backend

The DIMSE surfaces of the gateway — `DIMSE SCP` frontend, `DIMSE SCU` backend, and the C-MOVE routing logic between them — inherit the inherent properties of DIMSE: AE-title identity, optional DICOM-TLS, no native repudiation control, and a binary wire format whose parser is part of the gateway's trusted computing base.

This section is shared between inbound (SCP) and outbound (SCU) because the threats are largely symmetric.

## STRIDE Profile

| STRIDE | Dictionary refs | Manifestation in the gateway |
|---|---|---|
| Spoofing | `S2`, `S4`, `S8`, `S18` | Without TLS, the called/calling AE title is the only identity assertion on the wire. The JWT (PS3.7 User Identity, IdentityType=5) is checked only in archive mode with `[auth]`; in relay mode it is forwarded to the upstream PACS unchecked. DICOM-TLS with `tls_client_auth_dimse = "required"` binds the peer to a certificate from `tls_client_ca`. With `[auth] bind_identity` (default on), an archive token opens associations only for the calling AE title it was issued for, and a presented certificate must name that AE title too. |
| Tampering | `T3`, `T4`, `T9`, `T17`, `T18` | Without DICOM-TLS, C-STORE / C-MOVE payloads — including RT Plan beam parameters — can be modified in transit. The upstream `dicom-ul` upper layer is the only PDU parser in the path; integrity of the parsed PDU stream depends on it. |
| Repudiation | `R3`, `R7` | Operations are logged (SOP UIDs, AE titles, status codes) and shown in the admin UI's association and performance views, With `[atna.audit]` or `[atna.repository]`, each transfer and query is an ATNA audit record; there is still no signed transfer record, and Storage Commitment is not implemented in the gateway. A peer that denies sending or receiving a study cannot be cryptographically refuted. |
| Information Disclosure | `I2`, `I4`, `I9` | Plaintext DIMSE on any network the gateway shares with an attacker exposes patient identifiers, study metadata, and pixel data to anyone with traffic visibility. The retrieve cache keeps C-GET results on disk for a short time; it is keyed on the requesting token. |
| Denial of Service | `D3`, `D12`, `D13` | `max_associations` caps concurrent associations and `max_associations_per_peer` caps them per source IP; `idle_timeout_secs` reclaims slots from silent peers. There is still no per-AE *rate* limit, and the cap is keyed on IP. Parallel C-GET retrieve opens several associations to the upstream PACS per request, which a caller can use to amplify load on it. Malformed PDUs are handled by `dicom-ul`; the parser is not fuzzed. |
| Elevation of Privilege | `E4` | A bug in DIMSE parsing or in role-negotiation handling would execute in the gateway process's privilege context (LocalSystem on Windows by default — see [§7](07_findings_platform.md)). Rust mitigates memory-safety classes but does not prevent panics, denial-of-service via resource exhaustion, or logic errors. |

## Details

### Identity assertion is AE-title-only by default

DIMSE associations are accepted on the `[frontend.scp]` port without any cryptographic identity binding unless TLS or auth are turned on (`src/dimse/scp/handler.rs` builds the access control; `src/dimse/auth.rs` enforces it). When `[auth]` is absent, a peer that sets a calling AE title in the A-ASSOCIATE-RQ is treated as that AE for the duration of the association. This is consistent with the wider DICOM ecosystem — most installations rely on network controls and AE-title allowlists rather than per-association authentication — but it means `S2`, `S8`, and `S18` are open by default.

Two stronger postures are available, both opt-in:

- **DICOM-TLS with client certificates.** `tls_client_auth_dimse = "optional" | "required"` asks for a client certificate and verifies it against the shared `[frontend] tls_client_ca` at the handshake. A mode other than `off` without a CA, certificate or enabled TLS is refused at startup, so the setting fails closed.
- **JWT per association.** The PS3.7 User Identity sub-item (`IdentityType=5`). Only the archive backend validates it against `[auth.clients]`.

Operators should enable DICOM-TLS for any link that crosses a network they do not fully control, and combine it with client certificates or `[auth]` wherever calling AE titles are not centrally curated.

With `[auth]` in archive mode, identity binding (plan 31, `bind_identity`, on by default) ties the three identities together: the token's subject, the calling AE title and the client certificate's CN must all be the same AE title. A leaked token is then usable only under its own AE title, and a certificate issued to one modality cannot carry another's token (`S2`, `S8`). A mismatch in the calling AE title is refused with A-ASSOCIATE-RJ; a mismatch in the certificate is only known after the association request, so the accepted association is aborted at once. Without `[auth]` there is no token to bind to, and the AE title remains a claim.

### In relay mode the gateway validates nothing

When the backend is an upstream PACS or DICOMweb server, `[auth]` is deliberately not applied to the SCP: the token belongs to the backend. The gateway accepts the association and relays the presented JWT onward. `dicom-ul` does not expose the RQ's user identity to the handler, so the token is captured in the access-control hook and passed along from there. The upstream decides.

The consequence for STRIDE is that in relay mode, the gateway's own listener is open to anyone who can reach it. Its security is that of the upstream's token check plus any mTLS configured on the gateway. An upstream that accepts anonymous requests is reachable anonymously through the gateway. The backend `auth_token` makes this worse when set: it is sent whenever the client presented nothing, so an anonymous caller gets the gateway's own credential.

### Token comparison is not constant-time

In `src/auth.rs::validate_token`, the presented token's SHA-256 hash is compared to each registered client's `token_hash` using a normal `==` lookup. Token hashes are 32 bytes of high-entropy material, so the practical timing-attack window is small, but a constant-time comparison would close `S17` more cleanly. This applies to the token validation path in *all* frontends (DIMSE, DICOMWeb, FHIR), not only DIMSE. The admin UI already uses a constant-time comparison for its CSRF tokens.

### `RET<port>` C-MOVE auto-routing trusts the source IP

When a C-MOVE destination AE title matches the pattern `RET<port>`, the gateway derives the destination address from the *TCP source IP of the requesting association* and the port from the AE title suffix, then opens an outbound C-STORE association *without TLS* (`src/dimse/scp/cmove.rs`). The path is unconditional and bypasses `move_destinations`. It is a deliberate convenience for in-clinic round-tripping; the risk register flags it. From STRIDE:

- `S2` / `S18`: an attacker who can complete a TCP three-way handshake to the gateway (i.e. controls the source IP, e.g. via L2 attacks or an open VLAN) chooses the destination port the gateway will write to.
- `T9` / `I2` / `I9`: the resulting C-STORE leg is in cleartext by construction.

The destination host is always the caller's own address, so this is not an SSRF towards third parties. It does require a completed association, so where `[auth]` or mTLS is enforced it is reachable only by an authenticated caller. `disabled_services` can switch C-MOVE off on the SCP entirely where it is not needed.

### `dicom-ul` is the PDU parser

The gateway used to carry a forked copy of `dicom-ul` (`dicom-ul-patched/`) for C-GET role negotiation. The fork is gone; the gateway now depends on upstream `dicom-ul` 0.10, which closes the patch-lag concern (`T18`, `I19`) that the fork raised. What remains:

- **The parser is on the trust boundary.** PDU reading happens before any of the gateway's higher-level validation. A logic bug here is reachable by anyone who can complete a TCP connect (or TLS handshake, with mTLS required). Upstream `dicom-ul` advisories should trigger a rebuild. A fuzzing target against the PDU reader, run in CI against a malformed-PDU corpus, would still be worthwhile — see [§9](09_recommendations.md).
- **Dependency updates change behaviour.** Moving from 0.9 to 0.10 already needed code changes. Upgrades should be treated as security-relevant and re-tested, not auto-merged.

### Retrieve cache

WADO-RS `/metadata` on a DIMSE backend is a full C-GET, and a viewer asks for the pixel data right after. The retrieve cache (`src/backend/retrieve_cache.rs`) keeps the retrieved instances as Part-10 files under the instance directory's `retrieve-cache/`, created with mode `0700` on Unix and wiped at startup. Entries expire after an idle time and a maximum age and are bounded in size.

An entry is served only to a request with the same token as the one that filled it. Without that rule, the cache would hand data to a caller the PACS never checked (`I1`, `E10`). The residual exposure is PHI at rest for the cache's lifetime, with the same filesystem-only protection as the archive ([§6](06_findings_archive.md)). On Windows the directory inherits its parent's ACL.

### DICOM Audit Trail is opt-in

The gateway emits DICOM Audit Trail messages (PS3.15 A.5 / IHE ATNA) when `[atna.audit]` or `[atna.repository]` is configured (plan 43, arc42 ADR-26). C-STORE, C-FIND, C-GET and C-MOVE produce one message per study per association; in gateway mode both the client → gateway and the gateway → backend leg are recorded, with the client as requestor, so an ARR can join the modality's and the PACS's records through the gateway. A C-MOVE adds the leg to the move destination. Refused TLS handshakes, tokens, AE titles and `allowed_callers` entries are Security Alerts. This closes `R3` for deployments that send to an ARR outside the host ([§9](09_recommendations.md), item 8).

Without either section nothing is recorded: the admin UI's association list and performance tab remain an operational view, held in memory and lost on restart. Storage Commitment is still not implemented, so a peer's claim of what it received is not confirmed either way.

### Connection-flooding caps are per-process *and* per-peer

`max_associations` (in `[frontend.scp]`) caps total concurrent associations, mitigating `D3` and `D12` at the process level. On its own it did not distinguish a single misbehaving peer from many well-behaved ones, so a noisy caller could crowd out legitimate traffic.

`max_associations_per_peer` adds a second cap keyed on source IP, evaluated *before* the global one. A peer at its own cap is rejected with A-ASSOCIATE-RJ (Local Limit Exceeded) while slots remain for everyone else. The slot is freed before the A-RELEASE-RP is sent, so a peer that releases and immediately reconnects is not refused by its own previous association.

The cap is elastic by default: `max_associations` divided by the number of peers currently connected. A fixed fraction was tried first and rejected — it throttles the ordinary single-client case, which is precisely the case that should run at full speed. DICOM viewers routinely open one association per image and fan out an entire series at once, so a fixed quarter-share rejects most of a normal burst on an otherwise idle gateway.

Three limits remain:

- **The key is the source IP, not the calling AE title.** The association slot is claimed before the A-ASSOCIATE-RQ is parsed, so the AE title is not yet known. Several AEs behind one host or proxy therefore share a single budget.
- **It is a concurrency cap, not a rate limit.** A peer that opens and closes associations rapidly stays under the cap while still consuming disproportionate service. `idle_timeout_secs` bounds how long a *silent* peer can hold a slot but does not throttle churn.
- **Backend fan-out is not charged to the caller.** One C-GET can become several upstream associations (parallel retrieve, on by default). The backend pool is fair per operation, not per client, so the upstream PACS sees load proportional to what callers ask for, not to how many callers there are.

### Pipeline scripts run inside the gateway

`[[frontend.scp.pipelines]]` (plan 33) runs a Rhai script for every instance sent to a pipeline AE title. The script can change what is forwarded and create new instances for the backend (`T17`); any caller allowed to associate with the SCP can trigger it, and the called AE title is the only selector (`S2`). The script is code executed in the gateway process, so whoever can change the script file or the configuration can change data on its way to the target: they need the same protection as the binary (`E4`). The engine limits the damage a faulty script can do: no module loading or `eval`, no file access except DICOM files from one configured folder, no network, and a bound on operations per call against endless loops (`D3`). A failing `on_receive` fails the C-STORE rather than forwarding an instance that was meant to be changed. Pipelines are off unless configured, and each is logged at startup.

---

[← System Overview](02_system_overview.md) | Next: [Findings — DICOMWeb →](04_findings_dicomweb.md)
