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

## Config GUI setup

> _**[Screenshot needed]** — Config GUI TLS tab: cert path, key path, TLS version selector set to TLS 1.3, DIMSE TLS enabled._

1. Open `dicom-gateway-config`.
2. Set **Frontend mode** to `DIMSE`.
3. Navigate to the **TLS** tab.
4. Enter the certificate and key paths. The TUI will show TLS as active on the DIMSE frontend.
5. Set **DIMSE SCP port** to `2762`.
6. Save and restart the gateway.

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
