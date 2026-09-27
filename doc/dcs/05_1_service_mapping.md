# 5 Service and Interoperability Description

## 5.1 Mapping of Services to Application Entities

The following table maps each implemented DICOM service to the Application Entity that provides or uses it, and to the backend that is required.

| Service | AE / Role | Required Backend |
|---------|-----------|-----------------|
| Verification (C-ECHO) SCP | DICOM-GATEWAY-SCP | Any |
| Verification (C-ECHO) SCU | DIMSE SCU backend | `backend.mode = "dimse"` |
| Storage (C-STORE) SCP | DICOM-GATEWAY-SCP | Any |
| Storage (C-STORE) SCU (sub-op forwarding) | DICOM-GATEWAY-SCP (C-MOVE) | Any |
| Storage (C-STORE) SCU (direct forwarding) | DIMSE SCU backend | `backend.mode = "dimse"` |
| Q/R Find (C-FIND) SCP | DICOM-GATEWAY-SCP | Any |
| Q/R Find (C-FIND) SCU | DIMSE SCU backend | `backend.mode = "dimse"` |
| Q/R Get (C-GET) SCP | DICOM-GATEWAY-SCP | Any |
| Q/R Move (C-MOVE) SCP | DICOM-GATEWAY-SCP | Any |
| Q/R Move (C-MOVE) SCU | DIMSE SCU backend | `backend.mode = "dimse"` |
| WADO-RS Retrieve (Origin Server) | DICOM-GATEWAY-HTTP | Any |
| WADO-RS Retrieve (User Agent) | DICOMWeb backend | `backend.mode = "dicom_web"` |
| STOW-RS Store (Origin Server) | DICOM-GATEWAY-HTTP | Any |
| STOW-RS Store (User Agent) | DICOMWeb backend | `backend.mode = "dicom_web"` |
| QIDO-RS Search (Origin Server) | DICOM-GATEWAY-HTTP | Any |
| QIDO-RS Search (User Agent) | DICOMWeb backend | `backend.mode = "dicom_web"` |

The DICOMWeb backend serves either frontend. Behind the DICOMWeb HTTP frontend (`frontend.mode = "dicom_web"`) it translates between the binary (Part-10) and JSON encodings of the Studies Web Service; see [5.3.2.1.4](05_3_dicomweb_services.md#53214-encoding-switches). The WADO-RS metadata, bulk data and frames resources of the Origin Server need a backend that can supply them: the local archive, a DICOMWeb backend with `encoding = "json"`, or a DIMSE or binary DICOMWeb backend with its retrieve cache.
