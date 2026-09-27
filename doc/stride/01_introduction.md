# Introduction

## Purpose

The dicom-gateway translates between DIMSE (legacy DICOM-over-TCP) and DICOMWeb (HTTPS REST), optionally exposes a FHIR R4 read/search frontend, and can serve as a small local archive backed by SQLite and the filesystem. Each of these transports has its own security posture; the gateway's job is to bridge them without weakening any of them. This document captures, in a single place, the threats the gateway is exposed to and the way the current code addresses (or does not yet address) each one.

The analysis uses **STRIDE** — Spoofing, Tampering, Repudiation, Information disclosure, Denial of service, Elevation of privilege — as the categorisation. Specific threats are referenced by their code in the AAPM RTSEC *Medical Device STRIDE Threats Dictionary* (draft 0.1.1) so that this report can be read side-by-side with the RTSEC TPS analysis without re-defining vocabulary.

## Revision

First written in July 2026. Revised on 2026-09-27 to match the code as of the DICOM JSON work (plan 28). The revision adds the operator and test surfaces that did not exist in July — the browser admin UI, the observe endpoint, the archive browser — as [§8](08_findings_management.md). It also covers the features added to the data surfaces since then:

- frontend mTLS and the DIMSE JWT relay;
- per-service switches (`disabled_services`) and request concurrency caps;
- the non-standard DICOMweb DELETE, the changes feed, SEND-RS;
- DICOM JSON (metadata, bulk data, JSON STOW), CORS, the retrieve cache, and DICOMweb → DICOMweb encoding translation (plan 30).

The vendored `dicom-ul-patched` fork is gone; the gateway now uses upstream `dicom-ul` 0.10.

## Threat Model

The reference deployment is a public multi-vendor test archive, reached over the internet without a VPN. There, the connecting vendors are trusted users, and the attackers are **third parties** who can reach the listeners but hold no credentials. Clinical deployments behind a hospital network differ mainly in who can reach the listeners, not in which threats apply, so the findings are written for both.

## Scope

In scope:

- The gateway frontends: DIMSE SCP, DICOMWeb HTTP, FHIR HTTP.
- The gateway backends: DIMSE SCU, DICOMWeb client, FHIR client, Local Archive (SQLite + filesystem), and the DIMSE retrieve cache.
- The operator and test surfaces: the browser admin UI (`src/admin/`), the observe endpoint (Unix socket / named pipe) used by the tray and `attach`, and the archive browser (`src/archive_browser/`).
- The upstream `dicom-ul` upper-layer parser, which reads every DIMSE PDU before any of the gateway's own validation.
- The configuration file, secret material handled by the gateway, and the service-install posture on Windows and Linux.
- Operational logs and what they contain.

Out of scope (see also [index.md](index.md)):

- Hospital network attacks against shared infrastructure (DNS, ARP, NTP, AD).
- The tray application's desktop UI itself (`src/bin/service_gui/`). It is a local program run by the operator. Its certificate dialog writes key files and config, and those writes are covered where they matter ([§7](07_findings_platform.md), [§8](08_findings_management.md)).
- Cryptographic primitive correctness in upstream crates (`rustls`, `aws-lc-rs`, `ring`, `sha2`, `argon2`, `jsonwebtoken`).

## Methodology

1. **Component decomposition.** [§2](02_system_overview.md) breaks the gateway into the frontends, backends, internal modules, and external trust boundaries identified by reading the arc42 building-block view ([architecture/arc42/05_building_block_view.md](../../architecture/arc42/05_building_block_view.md)) and walking the `src/` tree.

2. **Per-component STRIDE walk.** Sections [§3](03_findings_dimse.md) through [§8](08_findings_management.md) take one trust boundary at a time. For each, a STRIDE table maps the relevant dictionary entries to the way the threat actually manifests in this codebase, and the prose underneath each table cites the specific code paths or configuration knobs involved.

3. **Cross-cutting summary and recommendations.** [§9](09_recommendations.md) consolidates the findings into a prioritised list, distinguishing items that have a code or configuration fix from items that need a design decision.

The analysis does not produce numeric risk scores. The RTSEC report scores per-link severity for the TPS using an Occurrence × Severity × Detectability triplet; for a gateway product that is operator-deployed into many different clinical contexts, severity and occurrence are determined by the deployment, not by the code. Where qualitative ratings are useful ("High / Medium / Low"), they appear in [§9](09_recommendations.md).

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
