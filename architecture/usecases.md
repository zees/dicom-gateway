# dicom-broker — Use Cases

Six deployment scenarios covering the supported frontend/backend combinations.
See [overview.md](overview.md) for the internal architecture.

---

## Scenario 1 — DIMSE SCP → DICOMWeb backend (plain)

A legacy DICOM application (modality, PACS, workstation) sends DIMSE requests to the broker,
which translates and forwards them to a DICOMWeb server.

```mermaid
flowchart LR
    client["Legacy DICOM App<br/>(modality / PACS)"]
    subgraph broker["dicom-broker"]
        fe["DIMSE SCP<br/>frontend"]
        be["DICOMWeb<br/>backend"]
        fe --> be
    end
    server["DICOMWeb Server<br/>(VNA / cloud PACS)"]

    client <-->|"DIMSE / TCP"| fe
    be <-->|"HTTPS"| server
```

```toml
[frontend]
mode = "dimse"

[backend]
mode = "dicom_web"

[frontend.scp]
ae_title = "BROKER"
host = "0.0.0.0"
port = 11112

[dicomweb]
base_url = "https://pacs.example.org/wado"

[log]
level = "info"
```

---

## Scenario 2 — DIMSE SCP → DICOMWeb backend (DICOM-TLS frontend)

Same as Scenario 1, but the broker accepts DICOM-TLS connections so the network path
from the calling AE to the broker is encrypted.

```mermaid
flowchart LR
    client["Legacy DICOM App<br/>(TLS-capable)"]
    subgraph broker["dicom-broker"]
        fe["DIMSE SCP<br/>frontend (TLS)"]
        be["DICOMWeb<br/>backend"]
        fe --> be
    end
    server["DICOMWeb Server<br/>(VNA / cloud PACS)"]

    client <-->|"DICOM-TLS / TCP"| fe
    be <-->|"HTTPS"| server
```

```toml
[frontend]
mode = "dimse"
tls_cert = "/etc/dicom-broker/cert.pem"
tls_key  = "/etc/dicom-broker/key.pem"

[backend]
mode = "dicom_web"

[frontend.scp]
ae_title = "BROKER"
host = "0.0.0.0"
port = 2762          # IANA well-known port for DICOM-TLS

[dicomweb]
base_url = "https://pacs.example.org/wado"
```

---

## Scenario 3 — DICOMWeb frontend → DIMSE SCU backend (plain)

A DICOMWeb-capable client (viewer, AI application, web frontend) queries the broker via
REST; the broker translates and forwards to a legacy DIMSE-only PACS.

```mermaid
flowchart LR
    client["DICOMWeb Client<br/>(viewer / AI app)"]
    subgraph broker["dicom-broker"]
        fe["DICOMWeb HTTP<br/>frontend"]
        be["DIMSE SCU<br/>backend"]
        fe --> be
    end
    server["Legacy PACS<br/>(DIMSE only)"]

    client <-->|"HTTP"| fe
    be <-->|"DIMSE / TCP"| server
```

```toml
[frontend]
mode = "dicom_web"

[backend]
mode = "dimse"

[frontend.dicomweb]
bind_addr = "0.0.0.0:8080"
path = "/dicomweb"

[dimse_client]
host = "pacs.example.org"
port = 11112
calling_ae_title = "BROKER"
called_ae_title  = "PACS"
max_connections  = 10
```

---

## Scenario 4 — DICOMWeb HTTPS frontend → DIMSE-TLS backend

Fully encrypted end-to-end: HTTPS inbound from the client, DICOM-TLS outbound to the PACS.

```mermaid
flowchart LR
    client["DICOMWeb Client<br/>(viewer / AI app)"]
    subgraph broker["dicom-broker"]
        fe["DICOMWeb HTTPS<br/>frontend"]
        be["DIMSE-TLS SCU<br/>backend"]
        fe --> be
    end
    server["Legacy PACS<br/>(DICOM-TLS)"]

    client <-->|"HTTPS / TLS"| fe
    be <-->|"DICOM-TLS / TCP"| server
```

```toml
[frontend]
mode = "dicom_web"
tls_cert = "/etc/dicom-broker/cert.pem"
tls_key  = "/etc/dicom-broker/key.pem"

[backend]
mode = "dimse"

[frontend.dicomweb]
bind_addr = "0.0.0.0:8443"
path = "/dicomweb"

[dimse_client]
host = "pacs.example.org"
port = 2762
calling_ae_title = "BROKER"
called_ae_title  = "PACS"
tls_server_name  = "pacs.example.org"   # presence enables DICOM-TLS
# tls_ca_cert    = "/etc/certs/ca.pem"  # optional: custom CA (default: OS trust store)
# tls_client_cert = "/etc/certs/me.pem" # optional: mutual TLS
# tls_client_key  = "/etc/certs/me.key"
```

---

## Scenario 5 — Local archive (both frontends simultaneously)

The broker stores and serves DICOM instances from a local file archive backed by SQLite.
Both a DIMSE SCP and a DICOMWeb HTTP server run side-by-side, sharing the same archive.
Modalities store via DIMSE; viewers retrieve via DICOMWeb (or vice versa).

```mermaid
flowchart LR
    modality["DICOM Modality<br/>(C-STORE sender)"]
    ae["Legacy DICOM AE<br/>(C-FIND / C-GET)"]
    viewer["DICOMWeb Client<br/>(viewer / AI app)"]

    subgraph broker["dicom-broker"]
        scp["DIMSE SCP<br/>frontend (TLS)"]
        archive["Local Archive<br/>(SQLite + filesystem)"]
        web["DICOMWeb HTTP(S)<br/>frontend"]
        scp <--> archive
        web <--> archive
    end

    modality <-->|"DICOM-TLS"| scp
    ae <-->|"DIMSE"| scp
    viewer <-->|"HTTPS"| web
```

```toml
[frontend]
mode = "both"
tls_cert = "/etc/dicom-broker/cert.pem"   # optional; enables TLS on both frontends
tls_key  = "/etc/dicom-broker/key.pem"

[backend]
mode = "archive"

[frontend.scp]
ae_title = "BROKER"
host = "0.0.0.0"
port = 2762              # or 11112 for plain DIMSE

[frontend.dicomweb]
bind_addr = "0.0.0.0:8443"   # or 8080 for plain HTTP
path = "/dicomweb"

[archive]
dir = "/var/lib/dicom-broker/store"
accept_any_aet = true

# Optional: restrict which calling AEs are allowed
# [[archive.allowed_callers]]
# aet = "MODALITY1"
# ip  = "10.0.1.50"

[log]
level = "info"
# file = "/var/log/dicom-broker/dicom-broker.log"
```

---

## Scenario 6 — DICOMWeb proxy (DICOMWeb frontend → DICOMWeb backend)

The broker acts as a transparent DICOMWeb gateway, e.g. to add TLS termination,
authentication, or routing in front of a DICOMWeb server.

```mermaid
flowchart LR
    client["DICOMWeb Client<br/>(viewer / AI app)"]
    subgraph broker["dicom-broker"]
        fe["DICOMWeb HTTPS<br/>frontend"]
        be["DICOMWeb<br/>backend"]
        fe --> be
    end
    server["DICOMWeb Server<br/>(VNA / cloud PACS)"]

    client <-->|"HTTPS / TLS"| fe
    be <-->|"HTTPS"| server
```

```toml
[frontend]
mode = "dicom_web"
tls_cert = "/etc/dicom-broker/cert.pem"
tls_key  = "/etc/dicom-broker/key.pem"

[backend]
mode = "dicom_web"

[frontend.dicomweb]
bind_addr = "0.0.0.0:8443"
path = "/dicomweb"

[dicomweb]
base_url = "https://upstream-pacs.example.org/wado"
```
