# 7 — Deployment View

## Supported platforms

| Platform | Service manager | Binary |
|---|---|---|
| Linux | systemd | `dicom-gateway` |
| Windows | Service Control Manager | `dicom-gateway.exe` |
| Any (interactive) | — | run with `run` subcommand |

## Typical network layout

```mermaid
graph LR
    subgraph Hospital network
        MOD["Modality<br/>DICOM-TLS :2762"]
        WS["PACS workstation<br/>DIMSE :11112"]
        VIEW["Web viewer<br/>HTTPS :8443"]
    end

    subgraph Server running dicom-gateway
        SCP["DIMSE SCP<br/>:2762 / :11112"]
        HTTP["DICOMWeb HTTP(S)<br/>:8080 / :8443"]
        ARC["Local archive<br/>/var/lib/…"]
    end

    subgraph External
        PACS["Remote PACS<br/>DIMSE / DICOMWeb"]
    end

    MOD -->|C-STORE TLS| SCP
    WS -->|C-FIND / C-GET| SCP
    VIEW -->|QIDO / WADO| HTTP
    SCP & HTTP <--> ARC
    SCP & HTTP <-->|optional forwarding| PACS
```

## Default ports

| Port | Protocol | Usage |
|---|---|---|
| 11112 | DIMSE (plain) | IANA assigned port for DICOM |
| 2762 | DICOM-TLS | IANA assigned port for DICOM-TLS |
| 8080 | HTTP | DICOMWeb frontend (plain) |
| 8443 | HTTPS | DICOMWeb frontend (TLS) |

## Config file locations

| Platform | Typical path |
|---|---|
| Linux | `/etc/dicom-gateway/config.toml` |
| Windows | `C:\ProgramData\DicomGateway\config.toml` |

See [../configuration.md](../configuration.md) and [INSTALL.md](../../INSTALL.md) for setup details.
