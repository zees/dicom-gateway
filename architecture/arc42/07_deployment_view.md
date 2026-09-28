# 7 — Deployment View

## Supported platforms

| Platform | Service manager | Scopes | Observe endpoint |
|---|---|---|---|
| Linux | systemd, unit `dicom-gateway-<stem>.service` | user (default, recommended, no root) or system | unix socket `<config dir>/.dicom-gateway-<stem>.sock` (0600, 0640 with `[observe] group`) |
| Windows | SCM, service `DicomGateway$<stem>` (runs as LocalSystem) | system only | named pipe `\\.\pipe\dicom-gateway-<stem>`, ACL for owner + config-file owner |
| Any (interactive) | — | — | same as above; `run` shows the TUI when stdout is a TTY |
| macOS | not implemented; `service_ctl` has the seam for launchd | — | — |

## Deployment folder: several instances per host

A deployment folder holds the two binaries and one `.toml` per instance. The file stem is the **instance name**, which appears in the service name, log file names and observe socket. Each instance runs *in place*: relative paths in its config resolve against the config's directory, so `logs/` and the archive stay beside it.

```mermaid
graph TD
    subgraph Host
        subgraph "DICOMGateway/ (deployment folder)"
            BIN["dicom-gateway<br/>dicom-gateway-tray"]
            C1["gateway.toml"]
            C2["archive.toml"]
            L["logs/&lt;date&gt;_&lt;time&gt;_&lt;stem&gt;.log"]
            A[("dicom-archive/<br/>+ SQLite index")]
            PEM["*.pem certificates"]
        end
        S1["service dicom-gateway-gateway"]
        S2["service dicom-gateway-archive"]
        TRAY["tray (operator session)"]
    end

    C1 -.-> S1
    C2 -.-> S2
    S1 & S2 --> L
    S2 --> A
    TRAY -->|"observe socket, per instance"| S1 & S2
    TRAY -->|"dicom-gateway service …<br/>(elevated if needed)"| S1 & S2
```

The tray is the only component that sees every config in the folder. That is why port-clash detection across instances (DIMSE, DICOMweb and admin ports) and the per-instance *Web UI* links live there.

## Typical network layouts

### Protocol bridge in a hospital network

```mermaid
graph LR
    subgraph Hospital network
        MOD["Modality / TPS"]
        VIEW["Web viewer"]
    end
    subgraph "gateway host"
        GW1["instance 'dimse-to-web'<br/>DIMSE SCP :11112 → DICOMweb backend"]
        GW2["instance 'web-to-pacs'<br/>DICOMweb :8080 → DIMSE backend"]
    end
    subgraph External
        VNA["DICOMweb VNA / cloud PACS"]
        PACS["Legacy PACS"]
    end
    MOD -->|"C-STORE / C-FIND / C-GET"| GW1 -->|HTTPS| VNA
    VIEW -->|"QIDO / WADO"| GW2 -->|"DIMSE (+TLS)"| PACS
```

### Public multi-vendor test archive (reference deployment)

```mermaid
graph LR
    subgraph Internet
        V1["Vendor DIMSE SCU"]
        V2["Vendor DICOMweb / FHIR client"]
    end
    subgraph "archive host"
        SCP["DIMSE SCP :11112<br/>(DICOM-TLS / mTLS optional)"]
        HTTP["DICOMweb + FHIR :5136<br/>(TLS 1.3)"]
        ADM["Admin UI 127.0.0.1:8443"]
        ABR["Archive browser 127.0.0.1:8090"]
        ARC[("archive")]
    end
    V1 --> SCP --> ARC
    V2 --> HTTP --> ARC
    ADM & ABR -. loopback only .- ARC
```

The instance runs `frontend.mode = "both"` with the archive backend and `[fhir] mode = "local"`. It is reached directly from the internet, not through a VPN. The threat model is third-party attackers; the connecting vendors are the intended users (see [§11](11_risks_and_technical_debt.md)). The admin UI and archive browser stay on loopback.

## Default ports

| Port | Protocol | Usage | Config key |
|---|---|---|---|
| 11112 | DIMSE | DIMSE SCP (IANA DICOM port) | `[frontend.scp] port` |
| 2762 | DICOM-TLS | Conventional DICOM-TLS port; the same key, when TLS is enabled | `[frontend.scp] port` |
| 8080 | HTTP(S) | DICOMweb frontend, mount `/dicomweb`; FHIR under `/fhir` on the same listener | `[frontend.dicomweb] bind_addr`, `path`; `[fhir] path` |
| 8443 (loopback) | HTTP(S) | Admin UI | `[admin] bind_addr` |
| 8090 (loopback) | HTTP | Archive browser | `[archive] browser_bind_addr` |
| configurable | DIMSE | C-MOVE listener of a DIMSE backend retrieving by C-MOVE | `[dimse_client] move_port` |

The admin port has the same default in every config file. Two instances that both enable the UI therefore clash: the second one logs an error and keeps serving DICOM without a UI. The tray warns about this before it happens.

Leaving loopback has requirements. A non-loopback admin `bind_addr` needs `admin.tls_cert`/`tls_key` and at least one `[[admin.users]]` account unless explicitly waived. A non-loopback archive browser has no protection at all (see [§11](11_risks_and_technical_debt.md)).

## Files an instance owns

| File | Location | Notes |
|---|---|---|
| `<stem>.toml` (+ `.bak`) | deployment folder | Watched; any change restarts the instance. Editors write a `.bak`, then write and rename atomically |
| `logs/<date>_<time>_<stem>.log` | `[log] dir`, default `logs/` beside config | New file per start and per `max_file_size`; pruned by `retain_days` / `max_files` |
| Archive dir + SQLite | `[archive] dir` | Part-10 files are the source of truth; the index is reconciled at startup |
| `learned-sop-classes.json`, retrieve cache | instance directory | DIMSE backend; the retrieve cache also for a binary DICOMweb backend behind a JSON frontend |
| Observe socket | beside config (or `$XDG_RUNTIME_DIR` if the path is too long) | Owner-only |

See [INSTALL.md](../../INSTALL.md) for installation and the [manual](../../doc/manual/index.md) for configuration ([reference](../../doc/manual/03_configuration_reference.md), [TLS](../../doc/manual/05_tls.md), [operations](../../doc/manual/06_operations.md)).
