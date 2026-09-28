# System Overview

This section names the components, actors, assets, and trust boundaries that the rest of the analysis works against. It does not re-derive the architecture — for that, see the arc42 [Building Block View](../../architecture/arc42/05_building_block_view.md), [Runtime View](../../architecture/arc42/06_runtime_view.md), and [Deployment View](../../architecture/arc42/07_deployment_view.md).

## Components

```mermaid
flowchart LR
    subgraph clients["External clients"]
        scu["DICOM SCU<br/>(PACS, modality)"]
        web["DICOMWeb client<br/>(viewer, workflow)"]
        fhirC["FHIR client<br/>(EMR, hook)"]
    end

    subgraph operators["Operators"]
        adminB["Admin browser"]
        tray["Tray / attach"]
        archB["Archive-browser user"]
    end

    subgraph gateway["Gateway process"]
        scp["DIMSE SCP<br/>frontend"]
        webF["DICOMWeb<br/>frontend"]
        fhirF["FHIR<br/>frontend"]
        dispatch{{"Backend dispatch<br/>(config-selected)"}}
        scuB["DIMSE SCU"]
        cache[("Retrieve cache")]
        webB["DICOMWeb<br/>client"]
        archive[("Local Archive<br/>SQLite + FS")]
        admin["Admin UI<br/>listener"]
        observe["Observe endpoint<br/>(socket / pipe)"]
        browser["Archive browser<br/>listener"]
    end

    subgraph upstream["Upstream"]
        pacs["Upstream PACS<br/>(SCP)"]
        webU["Upstream DICOMWeb<br/>server"]
        fhirU["FHIR push<br/>(optional)"]
        sub["FHIR subscriber<br/>(rest-hook target)"]
        dest["Client-chosen<br/>destination"]
    end

    scu --> scp
    web --> webF
    fhirC --> fhirF
    adminB --> admin
    tray --> observe
    archB --> browser

    scp --> dispatch
    webF --> dispatch
    fhirF --> dispatch
    browser --> archive

    dispatch --> scuB
    dispatch --> webB
    dispatch --> archive
    scuB --- cache

    scuB --> pacs
    webB --> webU
    archive -.->|push| fhirU
    archive -.->|deliver| sub
    webF -.->|SEND-RS| dest
    browser -.->|send| dest
```

The frontends parse incoming requests; the backend dispatch selects, per request type, which backend handles it. The "Operation mapping" table in the [README](../../README.md) is the canonical reference for which frontend operation goes to which backend operation. Individual services can be switched off per frontend and backend with `disabled_services` (for example no C-MOVE on the SCP, no STOW or SEND-RS on the DICOMweb frontend); a switched-off service is not registered at all.

Three further listeners sit beside the data path, each on its own address:

- The **admin UI** (`[admin]`, off by default, `127.0.0.1:8443`) shows live transfers, performance and SOP-class data, and can edit `config.toml`, issue client tokens and restart the service.
- The **observe endpoint** (a Unix socket or Windows named pipe) streams the same snapshot to the tray application and to `dicom-gateway attach`.
- The **archive browser** (`[archive] browser_bind_addr`, `127.0.0.1:8090`) is a test feature: a study tree over the local archive that can view, delete and send data.

A TUI (`src/tui/`) runs in-process for interactive observation; it reads the same state and does not accept network input.

## Actors

| Actor | Identity it presents | Trust assumption |
|---|---|---|
| DIMSE SCU (modality, PACS, workstation) | Calling AE Title; optionally a TLS client certificate; optionally a JWT via the PS3.7 User Identity sub-item (type 5) | Untrusted on the wire. In **archive** mode with `[auth]`, the JWT is validated. In **relay** mode the JWT is forwarded to the upstream PACS, which decides. With `tls_client_auth_dimse = "required"`, the peer must present a certificate issued by `tls_client_ca`. |
| DICOMWeb / FHIR HTTP client | Bearer token in `Authorization` (optional); TLS client certificate (optional) | As for DIMSE: validated in archive mode with `[auth]`, relayed otherwise; mTLS via `tls_client_auth_dicomweb`. |
| Browser page on an allowed origin | The origin listed in `cors_allowed_origins`, plus whatever token the page's user holds | Can call the DICOMweb routes from JavaScript. Trusted only as far as the operator trusts the listed origin. |
| Upstream PACS or DICOMWeb server (backend) | Server TLS cert (when TLS is on); AE title (for DIMSE) | Trusted to a level set by certificate verification and configured pinning. |
| FHIR subscriber (rest-hook target) | URL chosen by the subscription POST author | Defines an outbound HTTP request the gateway will make on its behalf. *See [§5](05_findings_fhir.md).* |
| SEND-RS caller | `destination` query parameter | Defines where the gateway will STOW data. *See [§4](04_findings_dicomweb.md).* |
| Admin UI operator | Username and argon2id password (`[[admin.users]]`), session cookie; optionally a client certificate | Near-fully trusted: can rewrite the configuration and restart the service. |
| Local observer (tray, `attach`) | OS account on the gateway host | Trusted by OS permissions on the socket or pipe. |
| Archive-browser user | None — the page has no login | Whoever can reach the listener. Loopback by default. |
| Operator | Filesystem access to `config.toml`, restart authority over the service | Fully trusted; can change every security control. |
| Service host | Windows LocalSystem account, or Linux `dicom-gateway` system user | Sets the upper bound on what a compromised gateway process can do. |

## Trust Boundaries

Nine trust boundaries are relevant for STRIDE:

1. **Network ↔ Data frontend.** DIMSE SCP on the configured `[frontend.scp]` port (DICOM-TLS optional, mTLS optional); DICOMWeb and FHIR on the `[frontend.dicomweb]` listener (`0.0.0.0:8080` by default).
2. **Frontend ↔ Backend dispatch.** In-process; not adversarial, but is where token-forwarding decisions are made.
3. **Backend ↔ Remote server.** DIMSE SCU to upstream PACS; DICOMWeb client; FHIR client.
4. **Process ↔ Local filesystem.** Reads `config.toml`; reads/writes the archive directory, SQLite database and retrieve cache; writes logs and, through the admin UI or tray, configuration and certificate files.
5. **Process ↔ Client-chosen destination.** Outbound traffic to an address supplied by a request, not by the operator: FHIR Subscription endpoints, SEND-RS `destination` URLs, and archive-browser send targets. Distinct from boundary 3 because the destination is *user-supplied*.
6. **Service host ↔ Gateway process.** Windows Service or systemd unit; defines the OS principal under which the process runs.
7. **Network ↔ Admin UI.** A separate listener with its own TLS material and accounts. Loopback by default; a non-loopback address requires TLS and at least one account unless explicitly waived.
8. **Local account ↔ Observe endpoint.** Unix socket mode `0600` (`0640` with an observer group), or a named pipe with a protected DACL.
9. **Network ↔ Archive browser.** No login, no TLS. Loopback by default, with a `Host` check against DNS rebinding.

## Assets

In order of patient-safety impact:

1. **Integrity and authenticity of DICOM objects in transit.** RT Plan / RT Struct / pixel data that reach a treatment-delivery system must be the ones the planning system approved. This is the highest-impact asset class; the RTSEC TPS analysis ranks the same data the most safety-critical thing on the wire.
2. **Confidentiality of PHI.** Patient name, identifiers, study metadata, and pixel data are all PHI under HIPAA and equivalent regimes. Besides the archive, PHI now also lives briefly in the retrieve cache (DIMSE backend, and a binary DICOMweb backend behind a JSON frontend) and in the admin UI's transfer views (UIDs, AE titles).
3. **Availability of the gateway.** Frontends and backends collectively are the critical path between modality and PACS in any deployment that uses them.
4. **Authentication material.** JWT signing key (`secret_key`), client-token hashes, admin password hashes and live session cookies, TLS private keys, backend OAuth client secrets and `auth_token`s.
5. **Audit information.** Logs, ring buffers, the changes feed, and any future DICOM Audit Trail messages.
6. **Operator-controlled configuration.** `config.toml` defines every security control; changing it is equivalent to changing the device's behaviour. It can be changed by editing the file, from the admin UI, or from the tray's certificate dialog.

## Data Flows Worth Singling Out

These flows behave differently from the rest and are referenced repeatedly later in this report:

- **`RET<port>` C-MOVE auto-routing.** When a C-MOVE destination AE title matches the pattern `RET<port>`, the gateway derives the destination IP from the source TCP socket and the port from the AE title, then opens a *plaintext* C-STORE association. It bypasses `move_destinations`. The arc42 risk register flags this; see [architecture/arc42/11_risks_and_technical_debt.md](../../architecture/arc42/11_risks_and_technical_debt.md). Discussed in [§3](03_findings_dimse.md).

- **Client-chosen destinations.** A FHIR Subscription's `channel.endpoint`, a SEND-RS `destination`, and an archive-browser send target are all addresses the requester picks and the gateway then sends to. None is checked against private, loopback or metadata addresses. Discussed in [§4](04_findings_dicomweb.md), [§5](05_findings_fhir.md) and [§8](08_findings_management.md).

- **Bearer token forwarding.** In relay mode the gateway validates nothing: a Bearer token (DICOMweb) or User Identity JWT (DIMSE) is forwarded byte-for-byte to the backend, which decides. A backend `auth_token` is used only when the client presented nothing. The gateway is an authentication pass-through, not a re-issuer. Only in archive mode does `[auth]` make the gateway itself the enforcement point.

- **DICOMweb → DICOMweb (plan 30).** A DICOMweb frontend may now relay to a DICOMweb backend, translating between the binary and JSON encodings. With a JSON backend, `/metadata` `BulkDataURI`s are rewritten to `{mount}/bulkdata-relay/…`, which the gateway fetches from the backend. That route faces whatever network the frontend faces. Its host is fixed by `[dicomweb] base_url`: the path is appended to it and cannot climb out of it, so it is no SSRF. The gateway checks no token on it, as on every relayed route; the backend authorises each request. With a binary backend, instances are retrieved into the retrieve cache on disk. `validate` refuses a `base_url` that is the gateway's own listener. Discussed in [§4](04_findings_dicomweb.md).

- **Configuration writes from the network.** The admin UI can rewrite `config.toml` and restart the service. On Linux a file watcher also restarts the process on any change to the file. A change made through the UI therefore takes effect without anyone touching the host. Discussed in [§8](08_findings_management.md).

---

[← Introduction](01_introduction.md) | Next: [Findings — DIMSE →](03_findings_dimse.md)
