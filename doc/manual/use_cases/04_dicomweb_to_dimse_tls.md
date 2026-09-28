# Scenario 4 — DICOMWeb HTTPS frontend → DIMSE-TLS backend

Fully encrypted end-to-end: HTTPS inbound from the client, DICOM-TLS outbound to the PACS.

**Typical use**: a zero-trust or compliance-driven environment where every network hop must be encrypted — a web viewer connects over HTTPS, and the legacy PACS backend uses DICOM-TLS (PS3.15).

---

## Architecture

```mermaid
flowchart LR
    client["DICOMWeb Client<br/>(viewer / AI app)"]
    subgraph gateway["dicom-gateway"]
        fe["DICOMWeb HTTPS<br/>frontend"]
        be["DIMSE-TLS SCU<br/>backend"]
        fe --> be
    end
    server["Legacy PACS<br/>(DICOM-TLS)"]

    client <-->|"HTTPS / TLS"| fe
    be <-->|"DICOM-TLS / TCP"| server
```

---

## Configuration

```toml
[frontend]
mode     = "dicom_web"
tls_cert = "/etc/dicom-gateway/cert.pem"
tls_key  = "/etc/dicom-gateway/key.pem"

[backend]
mode = "dimse"

[frontend.dicomweb]
bind_addr = "0.0.0.0:8443"
path = "/dicomweb"

[dimse_client]
host             = "pacs.example.org"
port             = 2762
calling_ae_title = "GATEWAY"
called_ae_title  = "PACS"
tls_server_name  = "pacs.example.org"   # presence enables DICOM-TLS
# tls_ca_cert    = "/etc/certs/ca.pem"  # optional: custom CA (default: OS trust store)
# tls_client_cert = "/etc/certs/me.pem" # optional: mutual TLS
# tls_client_key  = "/etc/certs/me.key"

[log]
level = "info"
```

### Key settings

| Setting | Value | Notes |
|---|---|---|
| `frontend.tls_cert` / `tls_key` | Cert + key paths | Enables HTTPS on the DICOMWeb frontend |
| `frontend.dicomweb.bind_addr` | `"0.0.0.0:8443"` | Standard HTTPS port |
| `dimse_client.port` | `2762` | IANA DICOM-TLS port |
| `dimse_client.tls_server_name` | PACS hostname | Presence of this key enables DICOM-TLS outbound |

---

## Admin UI setup

> _**[Screenshot needed]** — Admin UI Configuration, Frontend → TLS: certificate and key set, TLS for DICOMWeb ticked._

> _**[Screenshot needed]** — Admin UI Configuration, Backend → DIMSE Backend: Use TLS ticked, server name filled with the PACS hostname, and the certificate offered by a failed Test connection._

1. Enable the browser admin UI as in [Getting started](../01_getting_started.md#editing-the-configuration-in-the-browser), start the instance and open **Configuration** (the tray's **Web UI** button).
2. Under **Frontend → Mode**, set **Mode** to `dicom_web`; under **Frontend → DICOMWeb Frontend**, set **Bind address** to `0.0.0.0:8443`.
3. Under **Backend → Mode**, set **Mode** to `dimse`; under **Backend → DIMSE Backend**, enter the PACS **Host**, **Port** `2762` and AE titles.
4. Under **Frontend → TLS**, enter the gateway **Certificate** and **Private key** for the frontend HTTPS and tick **TLS for DICOMWeb** (or create a test pair with the tray's **Certificate → Frontend listeners…**).
5. Under **Backend → DIMSE Backend**, tick **Use TLS** and enter the PACS TLS **Server name** (SNI). For a PACS with a private CA, set **CA certificate**, or run **Test connection** and use **Trust & retry** on the certificate it shows.
6. Click **Save**. The instance restarts with the new configuration.

---

## Certificates required

| Where | Certificate | Purpose |
|---|---|---|
| Gateway frontend | Gateway's own cert + key | Served to DICOMWeb clients over HTTPS |
| DIMSE backend | PACS CA cert (optional) | Verify the PACS's TLS certificate |
| DIMSE backend | Client cert + key (optional) | Mutual TLS to the PACS |

---

## Verification

```bash
# QIDO-RS over HTTPS (skip cert check for self-signed)
curl -sk "https://localhost:8443/dicomweb/studies?PatientID=*" | python3 -m json.tool

# With proper CA trust
curl --cacert /path/to/ca.pem \
     "https://dicom-gateway.example.org:8443/dicomweb/studies?PatientID=*"
```

---

## Notes

- If the PACS's DICOM-TLS certificate is signed by an internal CA not in the OS trust store, add `tls_ca_cert = "/path/to/pacs-ca.pem"` under `[dimse_client]`.
- For mutual TLS to the PACS, add `tls_client_cert` and `tls_client_key` under `[dimse_client]`.
- The gateway uses a single shared certificate for both frontends. To serve a different certificate on only one frontend, use the `tls_dimse_enabled` / `tls_dicomweb_enabled` flags — but note that both frontends still share the same `tls_cert` / `tls_key` values.
