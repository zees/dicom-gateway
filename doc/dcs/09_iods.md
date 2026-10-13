# 9 Information Object Definitions (IODs)

## 9.1 Information Shared Across Multiple IODs

### 9.1.1 Common Modules

The DICOM Gateway does not create or modify DICOM objects. Received datasets are forwarded to the backend without attribute modification. The following attributes are read from incoming datasets for routing and indexing purposes only:

| Attribute | Tag | Used For |
|-----------|-----|----------|
| SOP Class UID | (0008,0016) | Presentation context matching, archive indexing |
| SOP Instance UID | (0008,0018) | Archive file naming, C-STORE-RSP, transfer log |
| Study Instance UID | (0020,000D) | Routing, archive directory, query |
| Series Instance UID | (0020,000E) | Routing, archive directory, query |
| Transfer Syntax UID | (0002,0010) | Transfer syntax negotiation for C-GET sub-ops |

### 9.1.2 Common Functional Group Macros

Not applicable.

### 9.1.3 Common Private Modules

No private attributes are added by the gateway. Private attributes present in received datasets are forwarded unchanged.

### 9.1.4 Coded Values

Not applicable.

## 9.2 Supported Storage SOP Classes

The list below is the built-in set. It can be extended with further SOP Classes, including private (vendor) storage SOP Classes, through `[frontend.scp] extra_sop_classes`, or opened to any proposed class with `accept_unknown_sop_classes`. Instances of such classes are stored and forwarded like any other. The accepted set also limits which classes a C-GET SCU can retrieve from the gateway (see 5.2.5.2).

The gateway accepts C-STORE and stores (or forwards) all of the following SOP classes. No IOD-specific attribute validation is performed beyond what is needed for routing.

| SOP Class Name | SOP Class UID |
|---------------|--------------|
| Computed Radiography Image Storage | 1.2.840.10008.5.1.4.1.1.1 |
| Digital X-Ray Image Storage – For Presentation | 1.2.840.10008.5.1.4.1.1.1.1 |
| Digital Mammography X-Ray Image Storage – For Presentation | 1.2.840.10008.5.1.4.1.1.1.2 |
| CT Image Storage | 1.2.840.10008.5.1.4.1.1.2 |
| Enhanced CT Image Storage | 1.2.840.10008.5.1.4.1.1.2.1 |
| Ultrasound Multi-frame Image Storage | 1.2.840.10008.5.1.4.1.1.3.1 |
| MR Image Storage | 1.2.840.10008.5.1.4.1.1.4 |
| Enhanced MR Image Storage | 1.2.840.10008.5.1.4.1.1.4.1 |
| MR Spectroscopy Storage | 1.2.840.10008.5.1.4.1.1.4.2 |
| Ultrasound Image Storage | 1.2.840.10008.5.1.4.1.1.6.1 |
| Secondary Capture Image Storage | 1.2.840.10008.5.1.4.1.1.7 |
| Multi-frame Grayscale Byte SC Image Storage | 1.2.840.10008.5.1.4.1.1.7.2 |
| Multi-frame True Color SC Image Storage | 1.2.840.10008.5.1.4.1.1.7.3 |
| Grayscale Softcopy Presentation State Storage | 1.2.840.10008.5.1.4.1.1.11.1 |
| X-Ray Angiographic Image Storage | 1.2.840.10008.5.1.4.1.1.12.1 |
| Enhanced X-Ray Angiographic Image Storage | 1.2.840.10008.5.1.4.1.1.12.1.1 |
| X-Ray Radiofluoroscopic Image Storage | 1.2.840.10008.5.1.4.1.1.12.2 |
| Nuclear Medicine Image Storage | 1.2.840.10008.5.1.4.1.1.20 |
| Parametric Map Storage | 1.2.840.10008.5.1.4.1.1.30 |
| Raw Data Storage | 1.2.840.10008.5.1.4.1.1.66 |
| Spatial Registration Storage | 1.2.840.10008.5.1.4.1.1.66.1 |
| Spatial Fiducials Storage | 1.2.840.10008.5.1.4.1.1.66.2 |
| Deformable Spatial Registration Storage | 1.2.840.10008.5.1.4.1.1.66.3 |
| Segmentation Storage | 1.2.840.10008.5.1.4.1.1.66.4 |
| Surface Segmentation Storage | 1.2.840.10008.5.1.4.1.1.66.5 |
| Tractography Results Storage | 1.2.840.10008.5.1.4.1.1.66.6 |
| Surface Scan Mesh Storage | 1.2.840.10008.5.1.4.1.1.68.1 |
| Surface Scan Point Cloud Storage | 1.2.840.10008.5.1.4.1.1.68.2 |
| Stereometric Relationship Storage | 1.2.840.10008.5.1.4.1.1.77.1.5.3 |
| Basic Text SR Storage | 1.2.840.10008.5.1.4.1.1.88.11 |
| Key Object Selection Document Storage | 1.2.840.10008.5.1.4.1.1.88.59 |
| Comprehensive SR Storage | 1.2.840.10008.5.1.4.1.1.88.33 |
| X-Ray Radiation Dose SR Storage | 1.2.840.10008.5.1.4.1.1.88.67 |
| Patient Radiation Dose SR Storage | 1.2.840.10008.5.1.4.1.1.88.73 |
| Enhanced X-Ray Radiation Dose SR Storage | 1.2.840.10008.5.1.4.1.1.88.76 |
| Encapsulated PDF Storage | 1.2.840.10008.5.1.4.1.1.104.1 |
| Positron Emission Tomography Image Storage | 1.2.840.10008.5.1.4.1.1.128 |
| Enhanced PET Image Storage | 1.2.840.10008.5.1.4.1.1.130 |
| RT Image Storage | 1.2.840.10008.5.1.4.1.1.481.1 |
| RT Dose Storage | 1.2.840.10008.5.1.4.1.1.481.2 |
| RT Structure Set Storage | 1.2.840.10008.5.1.4.1.1.481.3 |
| RT Beams Treatment Record Storage | 1.2.840.10008.5.1.4.1.1.481.4 |
| RT Plan Storage | 1.2.840.10008.5.1.4.1.1.481.5 |
| RT Brachy Treatment Record Storage | 1.2.840.10008.5.1.4.1.1.481.6 |
| RT Treatment Summary Record Storage | 1.2.840.10008.5.1.4.1.1.481.7 |
| RT Ion Plan Storage | 1.2.840.10008.5.1.4.1.1.481.8 |
| RT Ion Beams Treatment Record Storage | 1.2.840.10008.5.1.4.1.1.481.9 |
| RT Physician Intent Storage | 1.2.840.10008.5.1.4.1.1.481.10 |
| RT Segment Annotation Storage | 1.2.840.10008.5.1.4.1.1.481.11 |
| RT Radiation Set Storage | 1.2.840.10008.5.1.4.1.1.481.12 |
| C-Arm Photon-Electron Radiation Storage | 1.2.840.10008.5.1.4.1.1.481.13 |
| Tomotherapeutic Radiation Storage | 1.2.840.10008.5.1.4.1.1.481.14 |
| Robotic-Arm Radiation Storage | 1.2.840.10008.5.1.4.1.1.481.15 |
| Tomotherapeutic Radiation Record Storage | 1.2.840.10008.5.1.4.1.1.481.18 |
| C-Arm Photon-Electron Radiation Record Storage | 1.2.840.10008.5.1.4.1.1.481.19 |
| Robotic-Arm Radiation Record Storage | 1.2.840.10008.5.1.4.1.1.481.20 |
| RT Radiation Set Delivery Instruction Storage | 1.2.840.10008.5.1.4.1.1.481.21 |
| RT Treatment Preparation Storage | 1.2.840.10008.5.1.4.1.1.481.22 |
| Enhanced RT Image Storage | 1.2.840.10008.5.1.4.1.1.481.23 |
| Enhanced Continuous RT Image Storage | 1.2.840.10008.5.1.4.1.1.481.24 |
| RT Patient Position Acquisition Instruction Storage | 1.2.840.10008.5.1.4.1.1.481.25 |
| RT Beams Delivery Instruction Storage | 1.2.840.10008.5.1.4.34.7 |
| RT Brachy Application Setup Delivery Instructions Storage | 1.2.840.10008.5.1.4.34.10 |

## 9.3 C-FIND Return Key Attributes

The following attributes are used as query filters and/or returned in C-FIND responses and QIDO-RS results. Matching type support depends on the configured backend.

**Study Level (QueryRetrieveLevel = STUDY or PATIENT):**

| Attribute | Tag | VR | Query Key | Return Key |
|-----------|-----|----|-----------|------------|
| Query/Retrieve Level | (0008,0052) | CS | R | R |
| Study Date | (0008,0020) | DA | O | R |
| Study Time | (0008,0030) | TM | O | R |
| Accession Number | (0008,0050) | SH | O | R |
| Modalities in Study | (0008,0061) | CS | O | R |
| Study Description | (0008,1030) | LO | O | R |
| Patient's Name | (0010,0010) | PN | O | R |
| Patient ID | (0010,0020) | LO | O | R |
| Patient's Birth Date | (0010,0030) | DA | O | R |
| Patient's Sex | (0010,0040) | CS | O | R |
| Study Instance UID | (0020,000D) | UI | U | R |
| Study ID | (0020,0010) | SH | O | R |
| Referring Physician's Name | (0008,0090) | PN | O | R |

**Series Level (QueryRetrieveLevel = SERIES):**

| Attribute | Tag | VR | Query Key | Return Key |
|-----------|-----|----|-----------|------------|
| Query/Retrieve Level | (0008,0052) | CS | R | R |
| Modality | (0008,0060) | CS | O | R |
| Series Description | (0008,103E) | LO | O | R |
| Series Instance UID | (0020,000E) | UI | U | R |
| Series Number | (0020,0011) | IS | O | R |
| Series Date | (0008,0021) | DA | O | R |
| Series Time | (0008,0031) | TM | O | R |
| Performed Procedure Step Start Date | (0040,0244) | DA | O | R |
| Performed Procedure Step Start Time | (0040,0245) | TM | O | R |
| Study Instance UID | (0020,000D) | UI | U | R |

**Instance Level (QueryRetrieveLevel = IMAGE):**

| Attribute | Tag | VR | Query Key | Return Key |
|-----------|-----|----|-----------|------------|
| Query/Retrieve Level | (0008,0052) | CS | R | R |
| SOP Class UID | (0008,0016) | UI | O | R |
| SOP Instance UID | (0008,0018) | UI | U | R |
| Instance Number | (0020,0013) | IS | O | R |
| Series Instance UID | (0020,000E) | UI | U | R |
| Study Instance UID | (0020,000D) | UI | U | R |
| Patient ID | (0010,0020) | LO | O | R |
| *any other attribute* | | | O¹ | O¹ |

**Key:** R = Required; U = Unique key; O = Optional

¹ Local Archive backend: any attribute of the stored instances, sequences
included, can be a matching or return key at IMAGE level — provided the
identifier names one Series Instance UID or one SOP Instance UID (a single
value, no wildcards). See 9.4.

### 9.4 Local Archive: keys the archive cannot answer

The relay backends pass the identifier on unchanged. The Local Archive
answers the keys listed above from its index, and at IMAGE level also
returns Rows, Columns, Number of Frames, Bits Allocated and the RT Dose,
Structure Set and Plan labels from it. For every other key it behaves as
follows, whatever it has answered before:

| Level | Return key (empty) | Matching key (with a value) |
|-------|--------------------|-----------------------------|
| STUDY, SERIES | Left out of the response | **Refused** |
| IMAGE, with a single Series or SOP Instance UID | Read from the stored file | Matched on the stored file |
| IMAGE, without one | **Refused** | **Refused** |

A refused C-FIND gets a final C-FIND-RSP with status C000H (Unable to
process) and an Error Comment (0000,0902) naming the attribute and the
reason, for example `(300C,0060) needs SeriesInstanceUID or SOPInstanceUID
in the query`. A refused QIDO-RS search gets `400 Bad Request` with the same
text.

Matching on file attributes follows PS3.4 C.2.2.2: single value, wildcard
(`*`, `?`; ASCII case-insensitive, as on the indexed keys), universal, range
on DA/TM/DT, list of UIDs, and sequence matching (an instance matches when
any one item of its sequence matches every key of the query's single item).
A sequence key is returned with each item cut down to the keys of the
query's item; an empty query item returns the items whole. Values on binary
VRs (OB, OW, US, FL, …) cannot be matched and are refused; Pixel Data,
Overlay Data, Waveform Data and Encapsulated Document cannot be keys at all.
Bulk values nested in a returned sequence are returned empty.

Attributes of the query model rather than the instances — Instance
Availability, Retrieve AE Title, Modalities in Study at IMAGE level, the
Number of … Related … counts — are never read from files; as return keys
they are left out where the level does not compute them.
