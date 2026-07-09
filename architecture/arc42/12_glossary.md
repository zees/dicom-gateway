# 12 — Glossary

## DICOM terms

| Term | Definition |
|---|---|
| **AE / AE title (AET)** | Application Entity; a named DICOM endpoint (up to 16 characters) |
| **Association** | A negotiated DICOM connection over TCP, analogous to an HTTP session |
| **C-ECHO** | DICOM verification operation (ping) |
| **C-FIND** | DICOM query operation; returns matching study/series/instance records |
| **C-GET** | DICOM retrieve operation; server pushes instances back over the same association |
| **C-MOVE** | DICOM retrieve operation; server pushes instances to a third-party AE |
| **C-STORE** | DICOM store operation; sends one instance to a remote AE |
| **DIMSE** | DICOM Message Service Element; the classic request/response protocol over TCP |
| **DICOM-TLS** | TLS applied to a DICOM association (DICOM PS3.15) |
| **DICOMWeb** | REST API for DICOM (DICOM PS3.18): QIDO-RS, WADO-RS, STOW-RS |
| **PACS** | Picture Archiving and Communication System |
| **PDU** | Protocol Data Unit; the framing layer for DIMSE messages |
| **QIDO-RS** | Query based on ID for DICOM Objects — RESTful search |
| **SCU / SCP** | Service Class User (client) / Service Class Provider (server) |
| **SOP class** | Service-Object Pair class; identifies a DICOM service + storage type combination |
| **SOP instance UID** | Globally unique identifier for one DICOM instance |
| **STOW-RS** | Store Over the Web — RESTful DICOM storage |
| **Transfer syntax** | Encoding rules for a DICOM dataset (e.g. Implicit VR Little Endian, JPEG 2000) |
| **VNA** | Vendor Neutral Archive; a PACS-agnostic long-term image store |
| **WADO-RS** | Web Access to DICOM Objects — RESTful retrieve |

## Project-specific terms

| Term | Definition |
|---|---|
| **BackendTrait** | Rust trait defining the four operations all backends must implement: `echo`, `find`, `retrieve`, `store` |
| **GatewayState** | Shared in-process state struct holding live associations, counters, log ring buffer, and transfer queues |
| **Frontend** | The inbound side of the gateway (DIMSE SCP or DICOMWeb HTTP) |
| **Backend** | The outbound side of the gateway (DICOMWeb, DIMSE SCU, or Local Archive) |
| **InstanceData** | Internal type carrying raw DICOM bytes plus SOP class/instance UID and transfer syntax |
| **InstanceId** | Enum identifying a retrieve scope: Study, Series, or Instance |
| **Local Archive** | Built-in backend storing DICOM files on disk indexed by SQLite |
| **RET\<port\>** | Convention for C-MOVE auto-routing: a MoveDestination AE title of the form `RET11112` routes to the peer's IP on port 11112 |
