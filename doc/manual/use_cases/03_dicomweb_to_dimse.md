# Scenario 3 — DICOMWeb HTTP frontend → DIMSE SCU backend (plain)

A DICOMWeb-capable client (viewer, AI application, web frontend) queries the gateway via REST; the gateway translates and forwards to a legacy DIMSE-only PACS.

**Typical use**: modernising access to a legacy PACS — a web viewer or AI tool speaks DICOMWeb while the PACS only understands DIMSE.

---

## Architecture

```mermaid
flowchart LR
    client["DICOMWeb Client<br/>(viewer / AI app)"]
    subgraph gateway["dicom-gateway"]
        fe["DICOMWeb HTTP<br/>frontend"]
        be["DIMSE SCU<br/>backend"]
        fe --> be
    end
    server["Legacy PACS<br/>(DIMSE only)"]

    client <-->|"HTTP"| fe
    be <-->|"DIMSE / TCP"| server
```

---

## Configuration

```toml
[frontend]
mode = "dicom_web"

[backend]
mode = "dimse"

[frontend.dicomweb]
bind_addr = "0.0.0.0:8080"
path = "/dicomweb"

[dimse_client]
host             = "pacs.example.org"
port             = 11112
calling_ae_title = "GATEWAY"
called_ae_title  = "PACS"
max_connections  = 10

[log]
level = "info"
```

### Key settings

| Setting | Value | Notes |
|---|---|---|
| `frontend.dicomweb.bind_addr` | `"0.0.0.0:8080"` | Clients connect to this address and port |
| `frontend.dicomweb.path` | `"/dicomweb"` | URL prefix; full base URL is `http://<host>:8080/dicomweb` |
| `dimse_client.host` | PACS hostname or IP | |
| `dimse_client.called_ae_title` | PACS AE title | Must match the AE title registered in the PACS |
| `dimse_client.calling_ae_title` | `"GATEWAY"` | Register this AE title in the PACS as an allowed SCU |

---

## Admin UI setup

> _**[Screenshot needed]** — Admin UI Configuration, Backend → DIMSE Backend: PACS host, port and AE titles filled in._

1. Enable the browser admin UI as in [Getting started](../01_getting_started.md#editing-the-configuration-in-the-browser), start the instance and open **Configuration** (the tray's **Web UI** button).
2. Under **Frontend → Mode**, set **Mode** to `dicom_web`.
3. Under **Frontend → DICOMWeb Frontend**, enter the **Bind address** and **Mount path**.
4. Under **Backend → Mode**, set **Mode** to `dimse`.
5. Under **Backend → DIMSE Backend**, enter the PACS **Host**, **Port**, **Calling AE title** and **Called AE title**, and check them with **Test connection** (a C-ECHO).
6. Click **Save**. The instance restarts with the new configuration.

---

## Retrieve method: C-GET vs C-MOVE

By default the gateway uses **C-GET** to retrieve instances from the PACS. Some older PACS systems do not support C-GET; in that case, switch to C-MOVE:

```toml
[dimse_client]
host             = "pacs.example.org"
port             = 11112
calling_ae_title = "GATEWAY"
called_ae_title  = "PACS"
retrieve_method  = "c_move"
move_aet         = "GATEWAY_MOVE"   # AE title for the local C-STORE listener
move_port        = 11113           # TCP port for the local C-STORE listener
```

The gateway opens a second listener (`GATEWAY_MOVE` on port 11113) to receive the C-STORE sub-operations from the PACS. Register both `GATEWAY` and `GATEWAY_MOVE` in the PACS as known AEs.

Alternatively, use the `RET<port>` convention in `move_aet`:

```toml
move_aet = "RET11113"   # encodes both AE title pattern and port
```

---

## Verification

Query studies via QIDO-RS:

```bash
curl -s "http://localhost:8080/dicomweb/studies?PatientID=*" | python3 -m json.tool
```

Retrieve a study via WADO-RS:

```bash
curl -s "http://localhost:8080/dicomweb/studies/<StudyInstanceUID>" \
     -H "Accept: multipart/related; type=\"application/dicom\"" \
     -o study.multipart
```

---

## Notes

- There is no TLS on either side in this scenario. See [Scenario 4](04_dicomweb_to_dimse_tls.md) for an end-to-end encrypted variant.
- The gateway opens one outbound DIMSE association per C-STORE; `max_connections` limits the total concurrent associations.
- SEND-RS (Supplement 248) is available on the DICOMWeb frontend: `POST /dicomweb/studies/send-requests/<tx_uid>?destination=<url>`.
