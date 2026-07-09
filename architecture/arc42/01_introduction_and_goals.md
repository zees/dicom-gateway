# 1 — Introduction and Goals

## Purpose

dicom-gateway is a configurable protocol bridge between the classic DICOM wire protocol (DIMSE) and the modern DICOMWeb REST API. It allows legacy DICOM equipment (modalities, PACS workstations) to communicate with DICOMWeb servers, and vice versa, without modifying either side. A built-in local archive (SQLite + filesystem) can replace an external server entirely for testing or small deployments.

## Quality Goals

| Priority | Quality goal | Motivation |
|---|---|---|
| 1 | **Correctness** | Protocol translation must produce valid DICOM/DICOMWeb on both sides |
| 2 | **Transparency** | Every inbound and outbound operation is observable via the TUI and logs |
| 3 | **Reliability** | Runs unattended as a system service; recovers from transient errors |
| 4 | **Security** | TLS on all network paths; no credentials stored in plaintext beyond config |
| 5 | **Configurability** | All behaviour controlled by a single TOML file; no recompilation needed |

## Stakeholders

| Role | Expectation |
|---|---|
| DICOM system administrator | Drop-in service that bridges equipment without PACS vendor involvement |
| Clinical application developer | Stable DICOMWeb endpoint in front of legacy infrastructure |
| DevOps / IT operations | Standard systemd / Windows SCM integration, structured logs |
