# 3 Introduction

## 3.1 Revision History

| Version | Date | Author | Changes |
|---------|------|--------|---------|
| 1.0 | 2026-05-04 | IHE-RO Tooling Group | Initial release |

## 3.2 Audience

This Conformance Statement is intended for system integrators, PACS administrators, and clinical informaticists who need to evaluate the interoperability of the DICOM Gateway with other DICOM-compliant systems. The reader is expected to be familiar with the DICOM Standard (PS3.1 through PS3.18) and with TCP/IP networking.

## 3.3 Remarks

The DICOM Gateway is a configurable protocol bridge. Its exact conformance profile depends on the operating mode selected by site configuration:

- **DIMSE SCP frontend** (`frontend.mode = "dimse"` or `"both"`): accepts inbound DIMSE associations.
- **DICOMWeb HTTP frontend** (`frontend.mode = "dicomweb"` or `"both"`): exposes HTTP QIDO-RS, WADO-RS, STOW-RS endpoints.
- **DICOMWeb backend** (`backend.mode = "dicomweb"`): acts as a DICOMWeb client towards an upstream server.
- **DIMSE SCU backend** (`backend.mode = "dimse"`): acts as a DIMSE SCU towards an upstream PACS.
- **Local Archive backend** (`backend.mode = "archive"`): maintains a local SQLite + filesystem DICOM store.

Any frontend can be combined with any backend, subject to the constraints documented in 4.

## 3.4 Terms and Definitions

| Term | Definition |
|------|-----------|
| **Application Entity (AE)** | An end-point of a DICOM association (PS3.8) |
| **Association** | A connection between two AEs for exchanging DIMSE messages |
| **Origin Server** | DICOMWeb server role (PS3.18): processes incoming HTTP requests |
| **User Agent** | DICOMWeb client role (PS3.18): sends HTTP requests |
| **SCP** | Service Class Provider: the AE that provides a DICOM service |
| **SCU** | Service Class User: the AE that uses a DICOM service |
| **Transfer Syntax** | Encoding rules for a DICOM dataset (PS3.5) |
| **Presentation Context** | A negotiated (Abstract Syntax, Transfer Syntax) pair within an association |

## 3.5 Abbreviations

| Abbreviation | Meaning |
|-------------|---------|
| AE | Application Entity |
| AET | AE Title |
| CS | Code String (DICOM VR) |
| DA | Date (DICOM VR) |
| DS | Decimal String (DICOM VR) |
| DIMSE | DICOM Message Service Element |
| HTTP | HyperText Transfer Protocol |
| HTTPS | HTTP over TLS |
| IOD | Information Object Definition |
| IS | Integer String (DICOM VR) |
| LO | Long String (DICOM VR) |
| mTLS | Mutual TLS |
| PACS | Picture Archiving and Communication System |
| PDU | Protocol Data Unit |
| PDV | Protocol Data Value |
| PN | Person Name (DICOM VR) |
| Q/R | Query/Retrieve |
| QIDO-RS | Query based on ID for DICOM Objects by RESTful Services (PS3.18) |
| SH | Short String (DICOM VR) |
| SNI | Server Name Indication (TLS extension) |
| SOP | Service-Object Pair |
| STOW-RS | STore Over the Web by RESTful Services (PS3.18) |
| TLS | Transport Layer Security |
| TM | Time (DICOM VR) |
| TS | Transfer Syntax |
| UC | Unlimited Characters (DICOM VR) |
| UI | Unique Identifier (DICOM VR) |
| UID | Unique Identifier |
| UL | Unsigned Long (DICOM VR); also DICOM Upper Layer protocol |
| US | Unsigned Short (DICOM VR) |
| WADO-RS | Web Access to DICOM Objects by RESTful Services (PS3.18) |

## 3.6 References

| Reference | Title |
|-----------|-------|
| DICOM PS3.1 | Introduction and Overview |
| DICOM PS3.2 | Conformance |
| DICOM PS3.3 | Information Object Definitions |
| DICOM PS3.4 | Service Class Specifications |
| DICOM PS3.5 | Data Structures and Encoding |
| DICOM PS3.7 | Message Exchange |
| DICOM PS3.8 | Network Communication Support for Message Exchange |
| DICOM PS3.15 | Security and System Management Profiles |
| DICOM PS3.18 | Web Services |
| RFC 5246 | The Transport Layer Security (TLS) Protocol Version 1.2 |
| RFC 8446 | The Transport Layer Security (TLS) Protocol Version 1.3 |
