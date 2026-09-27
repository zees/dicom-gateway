# 1 — Introduction and Goals

## Purpose

dicom-gateway is a configurable protocol bridge between the classic DICOM wire protocol (DIMSE) and the DICOMweb REST API (PS3.18). It lets legacy DICOM equipment (modalities, PACS workstations, treatment planning systems) talk to DICOMweb servers, and DICOMweb clients (viewers, AI apps, browsers) talk to DIMSE-only PACS, without modifying either side.

A built-in local archive (SQLite + filesystem) can replace an external server entirely. In that mode the gateway is a small multi-protocol archive: it serves the same store over DIMSE, DICOMweb and a FHIR R4 query frontend, and it can publish its content to an external FHIR server.

The project is developed as IHE-RO tooling. The main deployment is a public multi-vendor test archive that vendors connect to over the internet (see [§7](07_deployment_view.md)).

## Requirements Overview

| Area | Capability |
|---|---|
| Frontends | DIMSE SCP (C-ECHO, C-FIND, C-GET, C-MOVE, C-STORE); DICOMweb (QIDO-RS, WADO-RS incl. metadata / bulk data / frames, STOW-RS binary and JSON, SEND-RS / Supplement 248); FHIR R4 (Patient, ImagingStudy, Subscription) |
| Backends | DICOMweb server; DIMSE PACS (C-FIND, C-GET or C-MOVE, C-STORE); local archive |
| Archive extras | Non-standard DELETE and `/changes` feed, FHIR rest-hook subscriptions, push to a remote FHIR server, startup reconciliation of index and files, archive browser page |
| Security | TLS on every network path, frontend mTLS, JWT access control on the archive, transparent credential relay to gateway backends |
| Operations | systemd / Windows SCM service, several instances per host, TUI, browser admin UI, tray application, desktop config editor, log rotation |
| Observability | Live associations, transfers, log ring, per-operation performance timings, SOP-class negotiation diagnostics |

## Quality Goals

| Priority | Quality goal | Motivation |
|---|---|---|
| 1 | **Correctness / interoperability** | Protocol translation must produce valid DICOM/DICOMweb on both sides and cope with the quirks of real vendor PACS: presentation-context limits, private SOP classes, association limits |
| 2 | **Transparency** | Every inbound and outbound operation can be observed in the TUI, the admin UI and the logs, including why it was slow or failed |
| 3 | **Security** | The gateway is exposed to the internet as a test archive, so TLS, mTLS, access control and limits must hold against third-party attackers |
| 4 | **Performance** | A hop through the gateway should add little to what the backend itself costs, including for large RT objects and whole-study retrieves |
| 5 | **Reliability** | Runs unattended as a service and recovers from transient backend errors (retries, back-pressure, reconciliation) |
| 6 | **Operability** | All behaviour lives in a single TOML file per instance; it can be edited from a desktop GUI or the browser, and saving it restarts the instance |

## Stakeholders

| Role | Expectation |
|---|---|
| DICOM system administrator | Drop-in service that bridges equipment without PACS vendor involvement |
| Clinical / RT application developer | Stable DICOMweb or DIMSE endpoint in front of legacy infrastructure; a test archive to connect against |
| IHE-RO test participants (vendors) | A public, multi-protocol archive that behaves according to the standard and shows what went wrong |
| DevOps / IT operations | Standard systemd / Windows SCM integration, several instances per host, structured and rotated logs |
| Maintainer | A codebase whose decisions and risks are documented (this document, the plans in `src/doc/`, the STRIDE analysis in `doc/stride/`) |
