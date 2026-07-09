# 1 Overview

## 1.1 Content and Transfer

Not applicable. The DICOM Gateway does not create or originate DICOM objects. It acts as a transparent protocol bridge; datasets are forwarded between frontends and backends without modification of image content.

### 1.1.1 Structured Reporting Root Template IDs

Not applicable.

## 1.2 DIMSE Services

The following table lists the DIMSE services implemented by the DICOM Gateway. The gateway operates simultaneously as SCP (receiving) on its DIMSE frontend and as SCU (sending) on its DIMSE backend. Both roles may be active at the same time in different operating modes.

| Service | SCU | SCP |
|---------|-----|-----|
| **1.2.1 Verification** | Yes (backend DIMSE mode) | Yes (frontend DIMSE mode) |
| **1.2.2 Storage** | Yes (C-MOVE sub-op forwarding, STOW forwarding) | Yes (frontend DIMSE mode) |
| **1.2.3 Workflow Management** | No | No |
| **1.2.4 Query/Retrieve** | Yes (backend DIMSE mode) | Yes (frontend DIMSE mode) |
| **1.2.5 Printing** | No | No |

### 1.2.1 Verification

| Role | Supported | SOP Class UID |
|------|-----------|---------------|
| SCP | Yes | 1.2.840.10008.1.1 |
| SCU | Yes | 1.2.840.10008.1.1 |

### 1.2.2 Storage

| Role | Supported | Comment |
|------|-----------|---------|
| SCP | Yes | Accepts all Storage SOP classes listed in 9 |
| SCU | Yes | Used for C-MOVE sub-op forwarding and DIMSE backend store |

### 1.2.3 Workflow Management

Not implemented.

### 1.2.4 Query/Retrieve

| SOP Class | SCU | SCP |
|-----------|-----|-----|
| Study Root Q/R – Find (1.2.840.10008.5.1.4.1.2.2.1) | Yes | Yes |
| Study Root Q/R – Move (1.2.840.10008.5.1.4.1.2.2.2) | Yes | Yes |
| Study Root Q/R – Get (1.2.840.10008.5.1.4.1.2.2.3) | No | Yes |
| Patient Root Q/R – Find (1.2.840.10008.5.1.4.1.2.1.1) | No | Yes |
| Patient Root Q/R – Move (1.2.840.10008.5.1.4.1.2.1.2) | No | Yes |
| Patient Root Q/R – Get (1.2.840.10008.5.1.4.1.2.1.3) | No | Yes |

### 1.2.5 Printing

Not implemented.

## 1.3 DICOM Web Services

The Studies Web Service is implemented in both roles: as an **Origin Server** (DICOMWeb HTTP frontend) and as a **User Agent** (DICOMWeb HTTP backend client).

| Web Service | User Agent | Origin Server |
|-------------|-----------|---------------|
| **1.3.1 URI Service (WADO-URI)** | No | No |
| **1.3.2 Studies Service** | Yes | Yes |
| **1.3.3 Worklist Service** | No | No |
| **1.3.4 Non-Patient Instance Service** | No | No |
| **1.3.5 Storage Commitment Service** | No | No |
| **1.3.6 Modality Scheduled Procedure Step Service** | No | No |
| **1.3.7 Modality Performed Procedure Step Service** | No | No |

### 1.3.2 Studies Service

| Transaction | User Agent | Origin Server |
|-------------|-----------|---------------|
| Retrieve (WADO-RS) | Yes | Yes |
| Store (STOW-RS) | Yes | Yes |
| Search (QIDO-RS) | Yes | Yes |

## 1.4 Media Services

Not implemented.

## 1.5 Real-Time Video Service

Not implemented.

## 1.6 De-identification Profiles

Not implemented. The DICOM Gateway does not de-identify datasets.

## 1.7 Specific Character Sets

The gateway does not restrict or validate the Specific Character Set (0008,0005) attribute. Character set handling is delegated to the underlying `dicom-rs` library for parsing and the peer system for encoding. Only the Default Character Repertoire (ISO-IR 6, i.e., no explicit character set declaration) is tested.
