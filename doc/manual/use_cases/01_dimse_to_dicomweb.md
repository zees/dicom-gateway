# Scenario 1 — DIMSE SCP → DICOMWeb backend (plain)

A legacy DICOM application (modality, PACS, workstation) sends DIMSE requests to the gateway, which translates and forwards them to a DICOMWeb server.

**Typical use**: bridging a legacy PACS or modality to a cloud VNA or cloud PACS that only exposes a DICOMWeb API.

---

## Architecture

```mermaid
flowchart LR
    client["Legacy DICOM App<br/>(modality / PACS)"]
    subgraph gateway["dicom-gateway"]
        fe["DIMSE SCP<br/>frontend"]
        be["DICOMWeb<br/>backend"]
        fe --> be
    end
    server["DICOMWeb Server<br/>(VNA / cloud PACS)"]

    client <-->|"DIMSE / TCP"| fe
    be <-->|"HTTPS"| server
```

---

## Configuration

```toml
[frontend]
mode = "dimse"

[backend]
mode = "dicom_web"

[frontend.scp]
ae_title = "GATEWAY"
host = "0.0.0.0"
port = 11112

[dicomweb]
base_url = "https://pacs.example.org/wado"

[log]
level = "info"
```

### Key settings

| Setting | Value | Notes |
|---|---|---|
| `frontend.scp.ae_title` | `"GATEWAY"` | Configure this AE title in the calling modality/PACS |
| `frontend.scp.port` | `11112` | Standard DICOM port; open this in your firewall |
| `dicomweb.base_url` | DICOMWeb server URL | Must not have a trailing slash |

---

## Config GUI setup

> _**[Screenshot needed]** — Config GUI Gateway tab: frontend mode = DIMSE, backend mode = DICOMWeb, AE title, host, port filled in._

1. Open `dicom-gateway-config`.
2. Set **Frontend mode** to `DIMSE`.
3. Set **Backend mode** to `DICOMWeb`.
4. Under **DIMSE SCP**, enter the AE title, bind address (`0.0.0.0`), and port (`11112`).
5. Under **DICOMWeb backend**, enter the base URL of the DICOMWeb server.
6. Save and restart the gateway.

---

## Verification

From a DICOM client, send a C-ECHO to the gateway:

```
echoscu -aet CALLER -aec GATEWAY <gateway-host> 11112
```

Expected: `C-ECHO-RSP STATUS_SUCCESS`.

Then perform a C-FIND at study level:

```
findscu -aet CALLER -aec GATEWAY -S -k QueryRetrieveLevel=STUDY \
        -k PatientID=* <gateway-host> 11112
```

Expected: results matching the DICOMWeb server's study list.

---

## Notes

- The DICOMWeb backend uses the OS trust store by default. For a self-signed certificate on the DICOMWeb server, add `tls_ca_cert = "/path/to/ca.pem"` under `[dicomweb]`.
- C-MOVE is supported: configure `[[move_destinations]]` entries for each AE title that will be used as a move destination.
- If the DICOMWeb server requires authentication, enable `[auth]` and configure a token — see [Authentication](../04_authentication.md).
