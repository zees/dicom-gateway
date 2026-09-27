# dicom-gateway — STRIDE Threat Analysis

A STRIDE-based threat analysis of the DICOM gateway. Findings are mapped to entries in the AAPM RTSEC *Medical Device STRIDE Threats Dictionary* (draft 0.1.1) so that the gateway's threat picture can be read in the same vocabulary used elsewhere in the RT community.

| # | Section | Contents |
|---|---|---|
| 1 | [Introduction](01_introduction.md) | Purpose, scope, methodology, how to read this analysis |
| 2 | [System Overview](02_system_overview.md) | Components, actors, trust boundaries, data flows, assets |
| 3 | [Findings — DIMSE Frontend and Backend](03_findings_dimse.md) | C-FIND/GET/MOVE/STORE/ECHO, AE-title trust, DICOM-TLS, vendored `dicom-ul-patched` |
| 4 | [Findings — DICOMWeb HTTP](04_findings_dicomweb.md) | QIDO-RS / WADO-RS / STOW-RS, Axum stack, Bearer token forwarding |
| 5 | [Findings — FHIR HTTP and Subscriptions](05_findings_fhir.md) | FHIR R4 Patient / ImagingStudy, rest-hook subscriptions, SSRF surface |
| 6 | [Findings — Local Archive](06_findings_archive.md) | SQLite schema, parameterised queries, on-disk DICOM, UID sanitisation |
| 7 | [Findings — Platform, Auth, Configuration, Deployment](07_findings_platform.md) | JWT auth, config secrets, service install, logging |
| 8 | [Recommendations](08_recommendations.md) | Prioritised mitigations and design follow-ups |

## Conventions

Threats are referenced by their RTSEC dictionary code: `S2`, `T9`, `R3`, `I2`, `D3`, `E4`, etc. The dictionary letter encodes the STRIDE category. Where a threat is the same on multiple connections, it is cited once per section rather than re-described.

Each finding cites the source it is derived from, either as `file:line` against this repository or as a section reference into the arc42 docs at [architecture/arc42/](../../architecture/arc42/index.md).

## Out of Scope

- Cryptographic primitives shipped by `rustls`, `aws-lc-rs`, `ring`, `sha2`, `jsonwebtoken` — assumed correct, only their *use* by this codebase is in scope.
- Hospital-network attacks against shared infrastructure (DNS, AD, NTP) — treated as environmental assumptions, not gateway findings.
- The browser admin UI (`src/admin/`) — it issues tokens, edits the configuration and can write trusted CA files, but postdates this analysis and is not threat-modelled here yet.

---

Next: [Introduction →](01_introduction.md)
