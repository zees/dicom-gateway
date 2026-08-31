# Findings — DIMSE Frontend and Backend

The DIMSE surfaces of the gateway — `DIMSE SCP` frontend, `DIMSE SCU` backend, and the C-MOVE routing logic between them — inherit the inherent properties of DIMSE: AE-title identity, optional DICOM-TLS, no native repudiation control, and a binary wire format whose parser is part of the gateway's trusted computing base.

This section is shared between inbound (SCP) and outbound (SCU) because the threats are largely symmetric.

## STRIDE Profile

| STRIDE | Dictionary refs | Manifestation in the gateway |
|---|---|---|
| Spoofing | `S2`, `S4`, `S8`, `S18` | When TLS is not configured, the called/calling AE title is the only identity assertion on the wire. The JWT path (PS3.7 User Identity, IdentityType=5) is only checked when `[auth]` is present in `config.toml`; otherwise any peer that can reach the listener is accepted. Default port 11112 is plaintext; DICOM-TLS uses 2762. |
| Tampering | `T3`, `T4`, `T9`, `T17`, `T18` | Without DICOM-TLS, C-STORE / C-MOVE payloads — including RT Plan beam parameters — can be modified in transit. The vendored `dicom-ul-patched` upper layer is the only PDU parser in the path; integrity of the parsed PDU stream depends on it. |
| Repudiation | `R3`, `R7` | Operations are logged (SOP UIDs, AE titles, status codes) but no signed transfer record is produced and Storage Commitment is not implemented in the gateway. A peer that denies sending or receiving a study cannot be cryptographically refuted. |
| Information Disclosure | `I2`, `I4`, `I9` | Plaintext DIMSE on any network the gateway shares with an attacker exposes patient identifiers, study metadata, and pixel data to anyone with traffic visibility. |
| Denial of Service | `D3`, `D12`, `D13` | `max_associations` caps concurrent associations and `max_associations_per_peer` caps them per source IP, so one caller cannot take the whole pool; `idle_timeout_secs` reclaims slots from peers that connect and go silent. There is still no per-AE *rate* limit (only a concurrency cap), and the cap is keyed on IP, so many AEs behind one proxy share a budget. Malformed PDUs are handled by `dicom-ul-patched`; the parser's behaviour under sustained malformed input is not formally fuzzed. |
| Elevation of Privilege | `E4` | A bug in DIMSE parsing or in role-negotiation handling would execute in the gateway process's privilege context (LocalSystem on Windows by default — see [§7](07_findings_platform.md)). Rust mitigates memory-safety classes but does not prevent panics, denial-of-service via resource exhaustion, or logic errors. |

## Details

### Identity assertion is AE-title-only by default

DIMSE associations are accepted on the configured `[scp]` port without any cryptographic identity binding unless TLS or auth are turned on (`src/dimse/scp/` listening code; `src/dimse/auth.rs` for JWT enforcement). When `[auth]` is absent, the gateway fast-paths past the access-control check: a peer that sets a calling AE title in the A-ASSOCIATE-RQ is treated as that AE for the duration of the association. This is consistent with the wider DICOM ecosystem — most installations rely on network controls and AE-title allowlists rather than per-association authentication — but it means `S2`, `S8`, and `S18` are open by default.

The gateway does support a stronger posture: DICOM-TLS (PS3.15) for transport authentication and PS3.7 User Identity sub-item (`IdentityType=5`, JWT bearer) for per-association identity. Both are opt-in. Operators should enable at least DICOM-TLS for any link that crosses a network they do not fully control, and combine it with `[auth]` for any deployment where calling AE titles are not centrally curated.

### Token comparison is not constant-time

In `src/auth.rs::validate_token`, the presented token's SHA-256 hash is compared to each registered client's `token_hash` using a normal `==` lookup. Token hashes are 32 bytes of high-entropy material, so the practical timing-attack window is small, but a constant-time comparison would close `S17` more cleanly. This applies to the JWT validation path in *all* frontends (DIMSE, DICOMWeb, FHIR), not only DIMSE.

### `RET<port>` C-MOVE auto-routing trusts the source IP

When a C-MOVE destination AE title matches the pattern `RET<port>`, the gateway derives the destination address from the *TCP source IP of the requesting association* and the port from the AE title suffix, then opens an outbound C-STORE association *without TLS*. This is documented as a deliberate convenience for in-clinic round-tripping; the risk register flags it. From STRIDE:

- `S2` / `S18`: an attacker who can complete a TCP three-way handshake to the gateway (i.e. controls the source IP, e.g. via L2 attacks or an open VLAN) chooses the destination port the gateway will write to.
- `T9` / `I2` / `I9`: the resulting C-STORE leg is in cleartext by construction.

This auto-routing path should be disabled unless the network segment between the gateway and the originating AE is treated as trusted-equivalent.

### Vendored `dicom-ul-patched`

The gateway ships a forked copy of the `dicom-ul` upper-layer crate (`dicom-ul-patched/`). The patch addresses C-GET role-negotiation echoing so that strict SCUs (notably `pynetdicom ≥ 2.0`) interoperate. The patch is small and well-scoped, but the presence of a vendored fork has two implications for STRIDE:

- **Patch lag relative to upstream (`T18`, `I19`, `E4`).** Security fixes to upstream `dicom-ul` do not flow in automatically. The fork should be tracked against upstream releases and the patch rebased when upstream issues PDU-related advisories.
- **Parser is on the trust boundary.** PDU reading happens before any of the gateway's higher-level validation. A logic bug here is reachable by anyone who can complete a TCP connect. The repository should grow a structured fuzzing target against the patched PDU reader (`dicom-ul-patched/src/pdu/reader.rs`), and a CI job that runs against a representative malformed-PDU corpus.

### No DICOM Audit Trail emitted

The gateway does not emit DICOM Audit Trail messages (PS3.15 chapter 12 / IHE ATNA). For deployments where the gateway sits in the path between a modality and a PACS, this leaves a gap between what those two devices log and what the gateway did in between. Closing `R3` properly requires either ATNA emission or an equivalent signed transfer log — see [§8](08_recommendations.md).

### Connection-flooding caps are per-process *and* per-peer

`max_associations` (in `[frontend.scp]`) caps total concurrent associations, mitigating `D3` and `D12` at the process level. On its own it did not distinguish a single misbehaving peer from many well-behaved ones, so a noisy caller could crowd out legitimate traffic.

`max_associations_per_peer` adds a second cap keyed on source IP, evaluated *before* the global one. A peer at its own cap is rejected with A-ASSOCIATE-RJ (Local Limit Exceeded) while slots remain for everyone else.

The cap is elastic by default: `max_associations` divided by the number of peers currently connected. A fixed fraction was tried first and rejected — it throttles the ordinary single-client case, which is precisely the case that should run at full speed. DICOM viewers routinely open one association per image and fan out an entire series at once, so a fixed quarter-share rejects most of a normal burst on an otherwise idle gateway.

Two limits remain:

- **The key is the source IP, not the calling AE title.** The association slot is claimed before the A-ASSOCIATE-RQ is parsed, so the AE title is not yet known. Several AEs behind one host or proxy therefore share a single budget.
- **It is a concurrency cap, not a rate limit.** A peer that opens and closes associations rapidly stays under the cap while still consuming disproportionate service. `idle_timeout_secs` bounds how long a *silent* peer can hold a slot but does not throttle churn.

---

[← System Overview](02_system_overview.md) | Next: [Findings — DICOMWeb →](04_findings_dicomweb.md)
