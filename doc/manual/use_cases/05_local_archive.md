# Scenario 5 — Local Archive (both frontends simultaneously)

The gateway stores and serves DICOM instances from a local file archive backed by SQLite. Both a DIMSE SCP and a DICOMWeb HTTP server run side-by-side, sharing the same archive. Modalities store via DIMSE; viewers retrieve via DICOMWeb (or vice versa).

**Typical use**: small imaging sites, development/test setups, or standalone workstations that need a self-contained DICOM archive without an external PACS.

---

## Architecture

```mermaid
flowchart LR
    modality["DICOM Modality<br/>(C-STORE sender)"]
    ae["Legacy DICOM AE<br/>(C-FIND / C-GET)"]
    viewer["DICOMWeb Client<br/>(viewer / AI app)"]

    subgraph gateway["dicom-gateway"]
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

---

## Configuration

```toml
[frontend]
mode     = "both"
tls_cert = "/etc/dicom-gateway/cert.pem"   # optional; enables TLS on both frontends
tls_key  = "/etc/dicom-gateway/key.pem"

[backend]
mode = "archive"

[frontend.scp]
ae_title = "GATEWAY"
host = "0.0.0.0"
port = 2762              # or 11112 for plain DIMSE

[frontend.dicomweb]
bind_addr = "0.0.0.0:8443"   # or 8080 for plain HTTP
path = "/dicomweb"

[archive]
dir            = "/var/lib/dicom-gateway/store"
accept_any_aet = true

# Optional: restrict which calling AEs are allowed
# [[archive.allowed_callers]]
# aet = "MODALITY1"
# ip  = "10.0.1.50"

[log]
level = "info"
# file = "/var/log/dicom-gateway/dicom-gateway.log"
```

### Key settings

| Setting | Value | Notes |
|---|---|---|
| `frontend.mode` | `"both"` | Runs DIMSE SCP and DICOMWeb HTTP simultaneously; only valid with archive backend |
| `archive.dir` | Local path | Must be writable by the gateway process user |
| `archive.accept_any_aet` | `true` | Set to `false` and add `[[archive.allowed_callers]]` to restrict access |
| `frontend.scp.port` | `2762` / `11112` | With or without TLS |
| `frontend.dicomweb.bind_addr` | `0.0.0.0:8443` / `0.0.0.0:8080` | With or without TLS |

---

## Archive directory layout

```
/var/lib/dicom-gateway/store/
  <StudyInstanceUID>/
    <SeriesInstanceUID>/
      <SOPInstanceUID>.dcm
  dicom-gateway.db          ← SQLite database
```

The SQLite database holds all metadata needed for C-FIND / QIDO-RS queries. The `.dcm` files hold the full DICOM datasets.

> _**[Screenshot needed]** — Admin UI Configuration, Backend → Archive: directory field, Accept any AE title, allowed callers table._

---

## Admin UI setup

> _**[Screenshot needed]** — Admin UI Configuration, Backend → Archive: directory, Accept any AE title, and the allowed callers table._

1. Enable the browser admin UI as in [Getting started](../01_getting_started.md#editing-the-configuration-in-the-browser), start the instance and open **Configuration** (the tray's **Web UI** button).
2. Under **Frontend → Mode**, set **Mode** to `both`.
3. Under **Frontend → DIMSE Frontend**, enter the **AE title**, **Host** and **Port**; under **Frontend → DICOMWeb Frontend**, the **Bind address** and **Mount path**.
4. Under **Backend → Mode**, set **Mode** to `archive`.
5. Under **Backend → Archive**, enter the archive **Directory**.
6. Optionally untick **Accept any AE title** and add allowed callers with **Add caller**.
7. Optionally enable TLS on both frontends under **Frontend → TLS**.
8. Click **Save**. The instance restarts with the new configuration.

---

## Restricting access by AE title and IP

```toml
[archive]
dir            = "/var/lib/dicom-gateway/store"
accept_any_aet = false

[[archive.allowed_callers]]
aet = "MODALITY1"
ip  = "10.0.1.50"

[[archive.allowed_callers]]
aet = "VIEWER"
ip  = "10.0.2.30"
```

Associations from AE titles / IPs not in this list are rejected at the association level.

---

## Without TLS

For development or trusted-network setups, omit the TLS settings:

```toml
[frontend]
mode = "both"

[frontend.scp]
ae_title = "GATEWAY"
host = "0.0.0.0"
port = 11112

[frontend.dicomweb]
bind_addr = "0.0.0.0:8080"
path = "/dicomweb"
```

---

## Verification

Store an instance from a modality (or use `storescu`):

```bash
storescu -aet MODALITY -aec GATEWAY <gateway-host> 11112 /path/to/file.dcm
```

Query via QIDO-RS:

```bash
curl -sk "https://localhost:8443/dicomweb/studies" | python3 -m json.tool
```

Retrieve via WADO-RS:

```bash
curl -sk "https://localhost:8443/dicomweb/studies/<StudyUID>" \
     -H "Accept: multipart/related; type=\"application/dicom\"" \
     -o study.multipart
```

---

## Notes

- The `"both"` frontend mode is only available with `backend.mode = "archive"` — a single archive instance is shared between the two frontends.
- The archive grows without automatic pruning; implement retention policies externally (e.g., a cron job that removes old `.dcm` files and the corresponding SQLite rows).
- The TUI shows separate counters for DIMSE and HTTP activity, letting you see both frontends at a glance.
