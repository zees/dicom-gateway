# Use Cases

Six annotated deployment scenarios covering all supported frontend/backend combinations, and one for changing instances on their way to a target. Each scenario includes an architecture diagram, a complete `config.toml`, and setup notes for the browser admin UI.

| # | Scenario | Frontend | Backend | TLS |
|---|---|---|---|---|
| [1](01_dimse_to_dicomweb.md) | DIMSE → DICOMWeb (plain) | DIMSE SCP | DICOMWeb | — |
| [2](02_dimse_to_dicomweb_tls.md) | DIMSE-TLS → DICOMWeb HTTPS | DIMSE SCP (TLS) | DICOMWeb | Frontend: DICOM-TLS |
| [3](03_dicomweb_to_dimse.md) | DICOMWeb → DIMSE (plain) | DICOMWeb HTTP | DIMSE SCU | — |
| [4](04_dicomweb_to_dimse_tls.md) | DICOMWeb HTTPS → DIMSE-TLS | DICOMWeb HTTPS | DIMSE SCU (TLS) | Both ends |
| [5](05_local_archive.md) | Local archive (both frontends) | DIMSE SCP + DICOMWeb | Local Archive | Optional |
| [6](06_dicomweb_proxy.md) | DICOMWeb HTTPS proxy | DICOMWeb HTTPS | DICOMWeb | Frontend: HTTPS |
| [7](07_scripted_pipelines.md) | Fixing up instances on the way to a target (pipeline script) | DIMSE SCP | any | Optional |

---

## Choosing a scenario

```
Is your client DIMSE-only (modality, legacy PACS, workstation)?
  └─ Yes → Scenarios 1, 2 (DIMSE frontend)
  └─ No (DICOMWeb client) → Scenarios 3, 4, 6 (DICOMWeb frontend)

Is your backend DIMSE-only (legacy PACS)?
  └─ Yes → Scenarios 3, 4 (DIMSE SCU backend)
  └─ No (DICOMWeb server) → Scenarios 1, 2, 6 (DICOMWeb backend)

Do you need a local storage archive?
  └─ Yes → Scenario 5 (Local Archive backend, both frontends)

Do you need TLS?
  └─ Frontend only → Scenario 2 (DICOM-TLS) or Scenario 6 (HTTPS)
  └─ Both ends → Scenario 4

Does a target need attributes the senders do not provide?
  └─ Yes → Scenario 7 (a pipeline AE title with a script)
```
