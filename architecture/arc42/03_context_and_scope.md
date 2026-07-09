# 3 — Context and Scope

## System Context

```mermaid
graph LR
    subgraph Clients
        C1["DICOM client<br/>(modality / PACS / AE)"]
        C2["DICOMWeb client<br/>(viewer / AI app / browser)"]
    end

    subgraph dicom-gateway
        B["Protocol bridge"]
    end

    subgraph Backends
        E1["DICOMWeb server<br/>(VNA / cloud PACS)"]
        E2["Legacy PACS<br/>(DIMSE only)"]
        E3["Local archive<br/>(SQLite + filesystem)"]
    end

    C1 <-->|"DIMSE / TCP (optionally TLS)"| B
    C2 <-->|"HTTP(S) / DICOMWeb REST"| B
    B <-->|"HTTPS / DICOMWeb REST"| E1
    B <-->|"DIMSE / TCP (optionally TLS)"| E2
    B <-->|"local I/O"| E3
```

## External Interfaces

| Interface | Direction | Protocol | Standard |
|---|---|---|---|
| DIMSE SCP | Inbound | TCP (DICOM-TLS optional) | DICOM PS3.7, PS3.15 |
| DICOMWeb HTTP(S) | Inbound | HTTP / HTTPS | DICOM PS3.18 |
| DICOMWeb backend | Outbound | HTTPS | DICOM PS3.18 (QIDO-RS, WADO-RS, STOW-RS) |
| DIMSE SCU | Outbound | TCP (DICOM-TLS optional) | DICOM PS3.7, PS3.15 |
| Local archive | Internal | SQLite + POSIX filesystem | — |
| Config file | Startup | TOML | — |
| Log output | Outbound | stdout / file | — |
