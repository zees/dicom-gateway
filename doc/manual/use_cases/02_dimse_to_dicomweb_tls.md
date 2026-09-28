# Scenario 2 — DIMSE-TLS SCP → DICOMWeb HTTPS backend

Same as Scenario 1, but the gateway accepts DICOM-TLS connections so the network path from the calling AE to the gateway is encrypted. The backend communicates over HTTPS.

**Typical use**: a TLS-capable modality or PACS on a regulated network segment must send images to a DICOMWeb server without exposing plain-text DICOM traffic.

---

## Architecture

```mermaid
flowchart LR
    client["Legacy DICOM App<br/>(TLS-capable)"]
    subgraph gateway["dicom-gateway"]
        fe["DIMSE SCP<br/>frontend (DICOM-TLS)"]
        be["DICOMWeb<br/>backend"]
        fe --> be
    end
    server["DICOMWeb Server<br/>(HTTPS)"]

    client <-->|"DICOM-TLS / TCP"| fe
    be <-->|"HTTPS"| server
```

---

## Configuration

```toml
[frontend]
mode     = "dimse"
tls_cert = "/etc/dicom-gateway/cert.pem"
tls_key  = "/etc/dicom-gateway/key.pem"

[backend]
mode = "dicom_web"

[frontend.scp]
ae_title = "GATEWAY"
host = "0.0.0.0"
port = 2762          # IANA well-known port for DICOM-TLS

[dicomweb]
base_url = "https://pacs.example.org/wado"

[log]
level = "info"
```

### Key settings

| Setting | Value | Notes |
|---|---|---|
| `frontend.tls_cert` | Path to PEM cert | Certificate chain; CN or SAN must match the hostname the client uses |
| `frontend.tls_key` | Path to PEM key | Private key matching the certificate |
| `frontend.scp.port` | `2762` | IANA DICOM-TLS port; configure this in the calling AE |
| `dicomweb.base_url` | `https://...` | `https://` prefix automatically enables TLS on the backend connection |

---

## Obtaining a certificate

For production, use a certificate issued by your CA or a public CA. For testing, generate a self-signed certificate:

```bash
openssl req -x509 -newkey rsa:4096 -days 365 -nodes \
  -keyout /etc/dicom-gateway/key.pem \
  -out    /etc/dicom-gateway/cert.pem \
  -subj "/CN=dicom-gateway.example.org" \
  -addext "subjectAltName=DNS:dicom-gateway.example.org,IP:192.168.1.10"
```

The calling DICOM AE must trust this certificate (import it into its CA trust store or configure the CA cert path in the AE).

---

## Admin UI setup

> _**[Screenshot needed]** — Admin UI Configuration, Frontend → TLS: certificate and key set, protocol versions TLS 1.3, TLS for DIMSE ticked._

1. Enable the browser admin UI as in [Getting started](../01_getting_started.md#editing-the-configuration-in-the-browser), start the instance and open **Configuration** (the tray's **Web UI** button).
2. Under **Frontend → Mode**, set **Mode** to `dimse`.
3. Under **Frontend → DIMSE Frontend**, set **Port** to `2762`.
4. Under **Frontend → TLS**, enter the **Certificate** and **Private key** paths and tick **TLS for DIMSE**. For a test certificate, use the tray's **Certificate → Frontend listeners…** instead, which fills in both paths and the tick.
5. Click **Save**. The instance restarts, and the TUI shows TLS as active on the DIMSE frontend.

---

## Verification

Use a TLS-capable DICOM client or `echoscu` with TLS flags:

```bash
echoscu --tls-aes --certificate /path/to/client.pem --private-key /path/to/client.key \
        --peer-certificate /path/to/server.pem \
        -aet CALLER -aec GATEWAY <gateway-host> 2762
```

---

## Notes

- The TLS version defaults to TLS 1.3. Set `tls_version_mode = "tls_1_3_with_fallback_1_2"` if the calling AE does not support TLS 1.3.
- To run without TLS on the DICOMWeb frontend while keeping DICOM-TLS on the DIMSE frontend, set `tls_dicomweb_enabled = false`.
