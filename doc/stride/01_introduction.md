# Introduction

## Purpose

The dicom-gateway translates between DIMSE (legacy DICOM-over-TCP) and DICOMWeb (HTTPS REST), optionally exposes a FHIR R4 read/search frontend, and can serve as a small local archive backed by SQLite and the filesystem. Each of these transports has its own security posture; the gateway's job is to bridge them without weakening any of them. This document captures, in a single place, the threats the gateway is exposed to and the way the current code addresses (or does not yet address) each one.

The analysis uses **STRIDE** — Spoofing, Tampering, Repudiation, Information disclosure, Denial of service, Elevation of privilege — as the categorisation. Specific threats are referenced by their code in the AAPM RTSEC *Medical Device STRIDE Threats Dictionary* (draft 0.1.1) so that this report can be read side-by-side with the RTSEC TPS analysis without re-defining vocabulary.

## Scope

In scope:

- The gateway frontends: DIMSE SCP, DICOMWeb HTTP, FHIR HTTP.
- The gateway backends: DIMSE SCU, DICOMWeb client, FHIR client, Local Archive (SQLite + filesystem).
- The vendored `dicom-ul-patched` upper-layer parser. This is custom DICOM protocol code shipped inside the gateway and so is part of its trusted computing base.
- The configuration file, secret material handled by the gateway, and the service-install posture on Windows and Linux.
- Operational logs and what they contain.

Out of scope (see also [index.md](index.md)):

- Hospital network attacks against shared infrastructure (DNS, ARP, NTP, AD).
- The browser admin UI (`src/admin/`), which postdates this analysis. It issues JWTs with `secret_key`, rewrites `config.toml`, and writes a backend's certificate chain as a trusted CA file when an operator accepts it after a failed connection test. It needs its own analysis. Threats it shares with the rest of the platform (e.g. plaintext `secret_key` on disk) are noted in [§7](07_findings_platform.md).
- Cryptographic primitive correctness in upstream crates (`rustls`, `aws-lc-rs`, `ring`, `sha2`, `jsonwebtoken`).

## Methodology

1. **Component decomposition.** [§2](02_system_overview.md) breaks the gateway into the frontends, backends, internal modules, and external trust boundaries identified by reading the arc42 building-block view ([architecture/arc42/05_building_block_view.md](../../architecture/arc42/05_building_block_view.md)) and walking the `src/` tree.

2. **Per-component STRIDE walk.** Sections [§3](03_findings_dimse.md) through [§7](07_findings_platform.md) take one trust boundary at a time. For each, a STRIDE table maps the relevant dictionary entries to the way the threat actually manifests in this codebase, and the prose underneath each table cites the specific code paths or configuration knobs involved.

3. **Cross-cutting summary and recommendations.** [§8](08_recommendations.md) consolidates the findings into a prioritised list, distinguishing items that have a code or configuration fix from items that need a design decision.

The analysis does not produce numeric risk scores. The RTSEC report scores per-link severity for the TPS using an Occurrence × Severity × Detectability triplet; for a gateway product that is operator-deployed into many different clinical contexts, severity and occurrence are determined by the deployment, not by the code. Where qualitative ratings are useful ("High / Medium / Low"), they appear in [§8](08_recommendations.md).

## How to Read

In the text, a reference like `S2` means *Spoofing threat S2 from the RTSEC dictionary* — "Spoofing the Identity of Communications Endpoints" in that case. The dictionary is grouped by STRIDE category:

| Category | Range |
|---|---|
| Spoofing | `S1` – `S18` |
| Tampering | `T1` – `T18` |
| Repudiation | `R1` – `R8` |
| Information Disclosure | `I1` – `I21` |
| Denial of Service | `D1` – `D13` |
| Elevation of Privilege | `E1` – `E17` |

Privacy threats (`P1` – `P15`) in the RTSEC dictionary are folded into Information Disclosure for this report, matching the convention chosen by the RTSEC report.

## Relationship to the arc42 documentation

This analysis sits next to, not inside, the arc42 documentation. The arc42 *Risks and Technical Debt* chapter ([architecture/arc42/11_risks_and_technical_debt.md](../../architecture/arc42/11_risks_and_technical_debt.md)) catalogues operational and product-quality risks; STRIDE here catalogues adversarial risks. Where the two overlap — for example the documented `RET<port>` auto-routing risk — this report cross-references the arc42 entry rather than restating it.

---

[← Index](index.md) | Next: [System Overview →](02_system_overview.md)
