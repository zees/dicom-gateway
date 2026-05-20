# System Overview

This section names the components, actors, assets, and trust boundaries that the rest of the analysis works against. It does not re-derive the architecture — for that, see the arc42 [Building Block View](../../architecture/arc42/05_building_block_view.md), [Runtime View](../../architecture/arc42/06_runtime_view.md), and [Deployment View](../../architecture/arc42/07_deployment_view.md).

## Components

```
                  +---------------------+
   DICOM SCU ---->| DIMSE SCP frontend  |---+
   (PACS, mod.)  +---------------------+    |
                                            |       +-------------------+
   DICOMWeb ---->+---------------------+    +------>| Backend           |
   client        | DICOMWeb frontend   |---->       | dispatch          |
   (browser,    +---------------------+    +------>| (config-selected) |
    workflow)                               |       +---------+---------+
                                            |                 |
   FHIR client ->+---------------------+    |        +--------+--------+--------+
   (EMR, hook)   | FHIR frontend       |---+         |        |                 |
                  +---------------------+              v        v                 v
                                                  +-------+ +-------+      +--------------+
                                                  | DIMSE | | DICOM |      | Local        |
                                                  |  SCU  | |  Web  |      | Archive      |
                                                  +---+---+ +---+---+      | (SQLite + FS)|
                                                      |         |           +------+-------+
                                                      v         v                  |
                                                +-----------+ +----------+         |
                                                | Upstream  | | Upstream |   +-----+------+
                                                | PACS      | | DICOMWeb |   | FHIR push  |
                                                | (SCP)     | | server   |   | (optional) |
                                                +-----------+ +----------+   +------------+
```

The frontends parse incoming requests; the backend dispatch selects, per request type, which backend handles it. The "Operation mapping" table in the [README](../../README.md) is the canonical reference for which frontend operation goes to which backend operation.

A TUI (`src/tui/`) runs in-process for interactive observation; it reads ring buffers populated by the frontends and backends and does not itself accept network input.

## Actors

| Actor | Identity it presents | Trust assumption |
|---|---|---|
| DIMSE SCU (modality, PACS, workstation) | Calling AE Title; optionally TLS client cert; optionally JWT via PS3.7 User Identity sub-item (type 5) | Untrusted on the wire. With JWT or DICOM-TLS configured, the asserted AE title is bound to a registered token or certificate. |
| DICOMWeb / FHIR HTTP client | Bearer token in `Authorization` header (optional); TLS client cert (optional) | Untrusted unless `[auth]` is configured and TLS is enabled. |
| Upstream PACS or DICOMWeb server (backend) | Server TLS cert (when TLS is on); AE title (for DIMSE) | Trusted to a level set by certificate verification and configured pinning. |
| FHIR subscriber (rest-hook target) | URL chosen by the subscription POST author | Defines an outbound HTTP request the broker will make on its behalf. *See [§5](05_findings_fhir.md) — this is the broker's primary SSRF surface.* |
| Operator | Filesystem access to `config.toml`, restart authority over the service | Fully trusted; can change every security control. |
| Service host | Windows LocalSystem account, or Linux `dicom-broker` system user | Sets the upper bound on what a compromised broker process can do. |

## Trust Boundaries

Six trust boundaries are relevant for STRIDE:

1. **Network ↔ Frontend.** DIMSE SCP on port 11112 (plain) or 2762 (DICOM-TLS); DICOMWeb and FHIR on the configured HTTP listener.
2. **Frontend ↔ Backend dispatch.** In-process; not adversarial, but is where token-forwarding decisions are made.
3. **Backend ↔ Remote server.** DIMSE SCU to upstream PACS; DICOMWeb client; FHIR client.
4. **Process ↔ Local filesystem.** Reads `config.toml`; reads/writes the archive directory and SQLite database; writes logs.
5. **Process ↔ FHIR subscriber.** Outbound HTTP to a URL supplied by a FHIR Subscription resource. Distinct from boundary 3 because the destination is *user-supplied*, not operator-supplied.
6. **Service host ↔ Broker process.** Windows Service or systemd unit; defines the OS principal under which the process runs.

## Assets

In order of patient-safety impact:

1. **Integrity and authenticity of DICOM objects in transit.** RT Plan / RT Struct / pixel data that reach a treatment-delivery system must be the ones the planning system approved. This is the highest-impact asset class; the RTSEC TPS analysis ranks the same data the most safety-critical thing on the wire.
2. **Confidentiality of PHI.** Patient name, identifiers, study metadata, and pixel data are all PHI under HIPAA and equivalent regimes.
3. **Availability of the broker.** Frontends and backends collectively are the critical path between modality and PACS in any deployment that uses them.
4. **Authentication material.** JWT signing key (`secret_key`), client-token hashes, TLS private keys, backend OAuth client secrets.
5. **Audit information.** Logs, ring buffers, and any future DICOM Audit Trail messages.
6. **Operator-controlled configuration.** `config.toml` defines every security control; changing it is equivalent to changing the device's behaviour.

## Data Flows Worth Singling Out

Three flows behave differently from the rest and are referenced repeatedly later in this report:

- **`RET<port>` C-MOVE auto-routing.** When a C-MOVE destination AE title matches the pattern `RET<port>`, the broker derives the destination IP from the source TCP socket and the port from the AE title, then opens a *plaintext* C-STORE association. The arc42 risk register flags this; see [architecture/arc42/11_risks_and_technical_debt.md](../../architecture/arc42/11_risks_and_technical_debt.md). Discussed in [§3](03_findings_dimse.md).

- **FHIR Subscription delivery.** The broker accepts a `Subscription.channel.endpoint` URL from a POST request and later POSTs to it. The destination is wholly under the requester's control. Discussed in [§5](05_findings_fhir.md).

- **Bearer token forwarding.** A token presented to a frontend is forwarded transparently to the backend; the broker is, intentionally, an authentication pass-through, not a re-issuer. This influences how repudiation and token-disclosure threats are scoped throughout the analysis.

---

[← Introduction](01_introduction.md) | Next: [Findings — DIMSE →](03_findings_dimse.md)
