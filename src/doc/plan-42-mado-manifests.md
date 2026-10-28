# Plan 42 — MADO imaging study manifests from the archive

> *Status: **plan written 2026-10-27**, nothing built. Based on the IHE RAD
> supplement "Manifest-based Access to DICOM Objects (MADO)", Rev. 1.2 Trial
> Implementation (2026-08-20), and the overview pages of its implementation
> guide at `https://profiles.ihe.net/RAD/MADO/1.0.0/`. The element-level
> requirements of the StructureDefinitions have not been checked yet (open
> decision 1).*

## Context

MADO lets a consumer read a small *imaging study manifest*, choose the
series or images it needs, and fetch only those with WADO-RS Retrieve
[RAD-107]. The manifest carries per-series and per-instance selection data
(modality, anatomic region, series number and description, instance number,
number of frames, key image titles) plus, per series, where to retrieve from
(a Retrieve URL and a Retrieve Location UID).

The profile has three actors:

| MADO actor | What it does | This gateway in archive mode |
|---|---|---|
| Imaging Document Source | Answers RAD-107 *Get Instances* for study, series and instance | **Exists**: the DICOMweb WADO-RS routes. The Rendered Instances option is covered by plan 36 |
| Content Creator | Produces manifests, in a DICOM KOS format and a FHIR format, configurable to emit either | **New** (this plan) |
| Imaging Document Consumer | Reads manifests and retrieves | Not in scope |

MADO leaves publishing and searching manifests to a document sharing profile
(MHD, MHDS, XDS.b, XDS-I.b). For MHD it defines a `DocumentReference`
envelope and maps its search parameters onto MHD fields (supplement
Appendix A). The local FHIR frontend ([fhir/mod.rs](../fhir/mod.rs)) is the
natural place for that: grouped with the Content Creator it becomes the MHD
**Document Responder**, answering Find Document References [ITI-67] and
Retrieve Document [ITI-68] for manifests of its own archive.

The existing FHIR frontend also has a defect this plan has to fix first:
[mapping.rs:100](../fhir/mapping.rs) writes the raw DICOMweb URL into
`ImagingStudy.endpoint.reference`. In R4 that element must reference an
`Endpoint` resource, and MADO needs an Endpoint on every series.

### Design decisions

1. **Manifests are derived from the index on request.** Nothing about a
   manifest's *content* is stored. A Bundle or KOS is built from the SQLite
   index (and, for key image titles, from the `instance_attrs` cache of
   plan 37) each time it is retrieved, so it always matches the archive.
2. **Manifest versions are recorded.** MADO requires that when shared
   content changes, a new manifest is created and the old one deprecated, and
   MHD needs a stable creation time (`DocumentReference.date`, the
   "Document Creation Date/Time" search parameter). So the archive keeps a
   small table of versions per study: id, fingerprint, created, superseded.
   The fingerprint is a hash over the indexed values the manifest is built
   from (step 3). When it changes, a new version is recorded and the
   previous one marked superseded.
3. **Versions are recorded eagerly and checked lazily.** A debounced task
   records a version when a study settles (the same `SubscriptionEvent`
   debounce [backend_push.rs](../fhir/backend_push.rs) uses). Every search
   and read also compares the stored fingerprint with the current one and
   records a new version on mismatch. Events alone would miss deletions,
   patient modifications (plan 32) and studies stored before this feature;
   the lazy check catches all of them without having to know where a change
   came from.
4. **A superseded manifest is listed, not retrievable.** Its
   `DocumentReference` stays searchable with `status = superseded` and a
   `relatesTo` pointing at its replacement. Retrieving its Bundle or KOS
   returns `410 Gone`, because the content it described no longer exists.
5. **The FHIR manifest is self-contained.** The `document` Bundle uses
   `urn:uuid:` full URLs and internal references, so it can be stored or
   forwarded elsewhere without resolving back to this server. The ids are
   derived from the version id, so the same version always yields the same
   Bundle.
6. **The KOS manifest is never stored in the archive.** Storing it would
   change the study it describes and create a new version, in a loop. It is
   generated as Part 10 on retrieval, like the FHIR Bundle.
7. **One WADO endpoint per archive.** All series reference the same
   `Endpoint` (`Endpoint/wado`), whose `address` is the gateway's public
   DICOMweb base URL, and the same configured Retrieve Location UID. A
   manifest URL must be absolute and reachable by the consumer, so a relative
   or loopback address is refused when MADO is on (step 1).
8. **MADO is opt-in.** `[fhir.mado] enabled = true`; without it the FHIR
   frontend behaves as today, except for the Endpoint fix (step 2), which
   applies always.

---

## Configuration

```toml
[fhir]
mode = "local"
path = "/fhir"
dicomweb_endpoint_url = "https://gateway.example.org/dicomweb"
public_url = "https://gateway.example.org/fhir"     # new; as [frontend.dicomweb] public_url

[fhir.mado]
enabled               = true
retrieve_location_uid = "2.25.1234567890..."        # required when enabled
formats               = ["fhir", "kos"]             # default ["fhir"]
organization_name     = "Example Imaging"           # Organization (custodian, creator owner)
organization_id       = "urn:oid:1.2.3.4"           # optional
accession_issuer      = "urn:oid:1.2.3.5"           # optional default when (0008,0051) is missing
```

- `dicomweb_endpoint_url` falls back to `[frontend.dicomweb] public_url`.
  `[fhir] public_url` falls back to the listener scheme and the request's
  `Host`, the way the DICOMweb routes build absolute URLs today.
- `validate` refuses `[fhir.mado]` unless `fhir.mode = "local"`, and refuses
  it when the resolved DICOMweb address is missing, relative, or on a
  loopback host. A `retrieve_location_uid` that is not a valid UID is also
  refused.
- The codes for `DocumentReference.type`, `category` and
  `context.practiceSetting` get built-in defaults (open decision 2) and can be
  overridden in `[fhir.mado]` once the defaults are settled.

---

## Implementation

### 1. Config: `src/config.rs`

- `FhirConfig` gets `public_url: Option<String>` and
  `mado: Option<MadoConfig>`.
- `MadoConfig` with the keys above; `formats` as `Vec<MadoFormat>`
  (`Fhir`, `Kos`), defaulting to `[Fhir]`, and not empty.
- `validate` rules as listed under *Configuration*.
- Config editor ([draft.rs](../config_edit/draft.rs),
  [form.rs](../admin/form.rs)): a MADO group under FHIR. Generating a
  `2.25.` UID for `retrieve_location_uid` with a button is open decision 3.

Tests: missing UID refused; relative and loopback addresses refused; the
fallback to `[frontend.dicomweb] public_url`; `mode = "remote"` with
`[fhir.mado]` refused.

### 2. Endpoint resource (all FHIR users): `src/fhir/`

- `types.rs`: an `Endpoint` type. `status = active`,
  `connectionType = http://terminology.hl7.org/CodeSystem/endpoint-connection-type#dicom-wado-rs`,
  `payloadType` (1..* in R4; value from the MADO WADO Endpoint profile, see
  open decision 1), `address` = the resolved DICOMweb base URL.
- `GET /fhir/Endpoint/{id}` and `GET /fhir/Endpoint` (only `wado` exists).
  Without a configured DICOMweb address there is no Endpoint and
  `ImagingStudy.endpoint` stays empty.
- [mapping.rs](../fhir/mapping.rs): `study_row_to_imaging_study` puts
  `Reference { reference: "Endpoint/wado" }` instead of the raw URL.
- [backend_push.rs](../fhir/backend_push.rs): the remote server needs the
  Endpoint too. Add `ensure_endpoint` next to `ensure_patient` (search by
  `address`, create if missing) and reference the remote id.
- CapabilityStatement: add `Endpoint`.
- **`_include` on the ImagingStudy search**: `_include=ImagingStudy:endpoint`
  adds the referenced Endpoint(s) to the searchset (`search.mode =
  include`), and `_include=ImagingStudy:subject` the Patient. Advertise both
  in the CapabilityStatement's `searchInclude` for ImagingStudy. Without
  this, a client that resolves Endpoints only from included resources finds
  none. dicom-browser does exactly that today: it probes `searchInclude`,
  turns `_include` off when it is missing, and then fails every retrieve
  with "no usable DICOMweb endpoint" once the reference is `Endpoint/wado`
  (dicom-browser plan 69 §2 also adds a direct `GET Endpoint/{id}`
  fallback, but older browser versions do not have it). Unsupported
  `_include` values are ignored, as FHIR allows.

This is a visible change for clients that read `endpoint.reference` as a
URL. It was never valid FHIR; note it in the changelog and the manual.

Tests: the ImagingStudy's endpoint resolves to an Endpoint whose address is
the configured URL; the push creates the Endpoint once; a search with
`_include=ImagingStudy:endpoint` returns the Endpoint once (with
`search.mode = include`) however many studies match, and one with
`_include=ImagingStudy:subject` returns each Patient once; the
CapabilityStatement lists both in `searchInclude`.

### 3. Index additions: `src/archive/schema.rs`, `ingest.rs`, `reconcile.rs`

MADO search and selection need values the index does not hold yet. New
`instances` columns, filled on ingest and for older rows by
`backfill_columns` (the same "NULL until backfilled, `''` when absent" rule
as the columns added before):

| Column | Source | Used for |
|---|---|---|
| `body_part_examined` | (0018,0015) | `series.bodySite`, the anatomic region (search and extension) |
| `accession_issuer` | (0008,0051) > (0040,0031) / (0040,0032) | Accession identifier system |
| `requests` | (0040,A370) Referenced Request Sequence: accession and issuer, Placer Order Number (0040,2016), Filler Order Number (0040,2017), Requested Procedure ID (0040,1001), Requested Procedure Code (0032,1064); as JSON | `ServiceRequest`s, the placer order search |
| `procedure_codes` | (0008,1032) Procedure Code Sequence, as JSON | `ImagingStudy.procedureCode`, the envelope's `context.event` |
| `timezone_offset` | (0008,0201) | Correct `started` and `period` |

Plus the version table:

```sql
CREATE TABLE IF NOT EXISTS mado_manifests (
    id                 TEXT    NOT NULL PRIMARY KEY,  -- version id, see below
    study_instance_uid TEXT    NOT NULL,
    fingerprint        TEXT    NOT NULL,
    created_at         INTEGER NOT NULL,
    superseded_at      INTEGER,
    superseded_by      TEXT
);
CREATE INDEX IF NOT EXISTS idx_mado_study ON mado_manifests(study_instance_uid, superseded_at);
```

- **Fingerprint:** SHA-256 over the study's instances ordered by SOP
  Instance UID, each contributing the indexed columns the manifest uses
  (patient, study, series and instance fields, and the new columns), plus the
  gateway's MADO config values that end up in the manifest (endpoint
  address, Retrieve Location UID). One SQL query per study, hashed in Rust.
- **Version id:** the first 16 bytes of SHA-256 over study UID and
  fingerprint, as 32 hex characters. The Bundle and the KOS derive their
  identifiers from it: Bundle `identifier` `urn:uuid:` (version 8 layout of
  the same bytes), KOS SOP Instance UID `2.25.<the bytes as an integer>`.
- `ArchiveStore::current_manifest(study_uid) -> ManifestVersion` computes
  the fingerprint, compares it with the open row, and inserts or supersedes
  in one transaction. A study with no instances left supersedes its last
  version with `superseded_by = NULL` (open decision 5).

Tests: ingest fills the columns from a dataset with a Referenced Request
Sequence; backfill fills older rows once; an added instance, a removed
instance and a patient modification each give a new version and supersede
the old one; the same content gives the same version id after a restart.

### 4. Manifest builders: `src/fhir/mado/` (new)

`mado/bundle.rs` builds the FHIR manifest for one version:

- `Bundle.type = document`, `identifier`, `timestamp = created_at`,
  `meta.profile` = the MADO Bundle profile canonical.
- Entries, all with `urn:uuid:` full URLs derived from the version id:
  - `Composition` first: `status = final`, `type` as the envelope's type,
    `subject`, `date`, `author` the creator Device, `title` from Study
    Description (or "Imaging study manifest"), one section referencing the
    ImagingStudy;
  - `Patient` (MadoPatient): from [mapping.rs](../fhir/mapping.rs)
    `study_row_to_patient`, plus `identifier` with the Issuer of Patient ID
    as system;
  - `Device` (MadoCreator): `type = MadoDeviceType#mado-creator`,
    manufacturer, name and version from the build, `owner` the Organization;
  - `Organization` (MadoCreatorOrganization): from `organization_name`/`_id`;
  - `ServiceRequest` (MadoRequestedProcedure), one per distinct request in
    `requests`: accession, placer and filler identifiers, requested procedure
    code;
  - `ImagingStudy` (MadoImagingStudy): the existing mapping, extended with
    the accession identifier (with issuer), `basedOn` the ServiceRequests,
    `procedureCode`, and per series: `endpoint` → the Endpoint entry, the
    Retrieve Location UID extension, `bodySite` and the anatomic region
    extension, and per instance the Number of Frames extension and, for KOS
    instances, the KOS Document Title extension (from (0040,A043) via the
    `instance_attrs` cache);
  - `Endpoint` (MadoWadoEndpoint), as in step 2. No web viewer Endpoint: the
    archive browser is loopback-only.
- `mado/anatomy.rs`: Body Part Examined → SNOMED CT coding for `bodySite`
  (a built-in table of the common CID 4031 values) and → the CID IHE-MADO1
  high-level region (the 12-row table of the supplement, keyed by its
  "Corresponding Body Part Examined" column plus the finer body parts that
  roll up into them). Unknown values get neither and are logged at `debug`.

`mado/kos.rs` builds the KOS manifest (when `formats` contains `kos`), as
Part 10 with Explicit VR Little Endian:

- Key Object Selection Document IOD with the KOS SOP Instance UID of step 3,
  a KO series whose UID is derived from the study, Instance Number 1;
- Patient module with Patient ID, Issuer of Patient ID and the qualifiers
  sequence (the supplement does not allow them to be absent; fall back to
  `accession_issuer`-style config default if needed, open decision 6);
- General Study, the Referenced Request Sequence from `requests`;
- Current Requested Procedure Evidence Sequence (0040,A375) with the
  Hierarchical Series Reference Macro: per series Retrieve URL (0008,1190)
  and Retrieve Location UID (0040,E011);
- SR content: TID 2010 with title (131560, DCM, "Manifest with
  Description"), as the supplement requires (6.X.2.9; CID 7010). Not
  (113030, DCM, "Manifest"): that is the XDS-I.b manifest title, and
  consumers use the title to tell a MADO manifest (with TID 1600 selection
  data) from an XDS-I.b one (dicom-browser plan 69 routes on it). Include
  TID 1600 Image Library with the series- and instance-level selection
  attributes.

Use the same `dicom-object` writing path the pipelines use for their KOS
(plan 34). Builders are pure functions of rows + config, so they are
unit-testable without a server.

Tests: a CT study and a multi-frame study map to the expected Bundle (golden
JSON); the KOS round-trips through `dicom-object` and carries the evidence
sequence with both retrieve attributes; an unknown body part gives no
region.

### 5. MHD Document Responder routes: `src/fhir/mado/handlers.rs`

Mounted in `build_fhir_router` only when MADO is enabled:

| Route | Transaction | Returns |
|---|---|---|
| `GET /fhir/DocumentReference` | ITI-67 | Bundle `searchset` of envelopes |
| `GET /fhir/DocumentReference/{id}` | ITI-67 read | One envelope |
| `GET /fhir/Bundle/{version}` | ITI-68 (FHIR format) | `application/fhir+json` |
| `GET /fhir/Binary/{version}` | ITI-68 (KOS format) | `application/dicom` by default; the FHIR `Binary` resource (base64) when `Accept` is `application/fhir+json` |

**Envelope** (one per version and format, id `{version}-fhir` /
`{version}-kos`):

- `meta.profile` the MADO envelope profile for the format;
  `masterIdentifier` the Bundle identifier or the KOS SOP Instance UID (as
  `urn:oid:`), also repeated in `identifier`;
- `status` `current` or `superseded`, `relatesTo` `replaces` for the
  previous version and `transforms` between the two formats of one version;
- `type`, `category` (open decision 2), `subject` `Patient/{id}`,
  `date = created_at`, `author` and `custodian` (the creator Device and
  Organization, as contained resources);
- `content[0].attachment`: `contentType`, absolute `url` to the route above,
  `title`, `creation`; `content[0].format` with
  `urn:ihe:rad:MADO:fhir-manifest:2026` (system
  `urn:oid:1.3.6.1.4.1.19376.1.2.7.1`) or `1.2.840.10008.5.1.4.1.1.88.59`
  (system `urn:oid:1.2.840.10008.2.6.1`);
- `context.event`: modality codes (DCM) and anatomic regions (SCT);
  `context.period` from Study Date/Time and the latest Series Date/Time;
  `context.practiceSetting`; `context.related`: `ImagingStudy/{id}` with
  the Study Instance UID identifier, the accession as identifier, and each
  ServiceRequest identifier.

**Search parameters**, mapped as in supplement Appendix A:

| Parameter | Matches |
|---|---|
| `patient`, `subject`, `patient.identifier` | the patient (resolved through the archive's patient id mapping) |
| `status` | default `current` when absent, as MHD consumers expect |
| `period` | overlap with Study Date/Time |
| `date` | version `created_at` ("Document Creation Date/Time") |
| `event` | modality code or anatomic region code |
| `related:identifier`, `related` | Study Instance UID, accession, placer order number |
| `identifier` | masterIdentifier or entry id |
| `format` | the format code, selects envelopes of that format only |
| `category`, `type`, `setting` | the configured codes (match or no results) |
| `_count`, paging | as in the existing ImagingStudy search |

Unsupported parameters are ignored and listed in `Bundle.link` `self`
without them, as FHIR prescribes for lenient handling.

The search narrows on the existing `find_studies` filters first (patient,
date, modality, accession, study UID), then on the new columns, then calls
`current_manifest` for each matched study (design decision 3). For
`status=superseded` it reads the `mado_manifests` table directly.

`410 Gone` for a superseded version on `Bundle` and `Binary`; `404` for an
unknown id; `406` when `Binary` is asked for a format not in `formats`.

CapabilityStatement: add `DocumentReference` with these search parameters,
`Bundle`, `Binary`; `instantiates` the MHD Document Responder capability
statement canonical.

The routes sit in the same router as the existing FHIR routes and get the
same access control.

Tests: search by patient and modality returns current envelopes only; a
changed study returns the new envelope and the old one under
`status=superseded`; `related:identifier` by Study UID and by accession;
`Binary` content negotiation; `410` on a superseded Bundle.

### 6. Eager versions: `src/fhir/mado/recorder.rs`

- A task on the `SubscriptionEvent` broadcast, debounced per study like
  `start_fhir_backend_push_task`. Factor the debounce map out of
  [backend_push.rs](../fhir/backend_push.rs) into a small shared helper
  instead of copying it.
- On settle: `current_manifest(study_uid)`. That is all it does; the lazy
  check of design decision 3 keeps correctness when an event is missed.
- Started only when `fhir.mode = "local"` and MADO is enabled.

### 7. Documentation

- `doc/manual/03_configuration_reference.md`: `[fhir] public_url`,
  `[fhir.mado]`.
- `doc/manual`: a section "Imaging study manifests (MADO)" with an ITI-67 →
  ITI-68 → WADO-RS walk-through using `curl`.
- `doc/dcs`: the FHIR section lists `Endpoint`, `DocumentReference`,
  `Bundle`, `Binary`; a MADO actor table (Content Creator, Imaging Document
  Source) with the formats and options claimed, and the ATNA/CT grouping
  gap.
- `doc/arc42`: an ADR, "manifests derived from the index; only versions
  stored".
- `doc/stride`: the new routes return the same PHI as ImagingStudy;
  `DocumentReference` search by `patient.identifier` is a new lookup path
  under the same access control; the Endpoint publishes the DICOMweb base
  URL.

---

## What stays the same

- The DICOMweb routes. MADO only requires what WADO-RS already serves.
- The FHIR frontend without `[fhir.mado]`: Patient, ImagingStudy and
  Subscription behave as today, apart from the Endpoint reference (step 2).
- `[fhir] mode = "remote"`: it pushes ImagingStudy (now with an Endpoint)
  and no manifests.
- The archive's study content. Manifests are never stored as DICOM
  instances.

## Verification

- `cargo build --all-targets`, `cargo test`, plus the tests of steps 1–5.
- **FHIR validation:** run the HL7 FHIR validator with the MADO IG package
  on a Bundle and both envelopes of a CT study, a multi-frame study and a
  study with a KOS. No errors.
- **KOS validation:** `dciodvfy` on the generated KOS manifest. No errors.
- **End to end:** store a CT study through DIMSE. ITI-67 by patient and
  modality returns one envelope per configured format. ITI-68 returns the
  Bundle. Take a series' Endpoint address and UIDs from it and retrieve the
  series with WADO-RS: the instance count matches the manifest.
- **New version:** C-STORE one more instance into the study. The next ITI-67
  returns a new envelope with a later `date` and `relatesTo replaces`; the
  old one appears only with `status=superseded`, and its Bundle URL answers
  `410`.
- **Patient modification** (plan 32) on the study gives a new version under
  the new patient.
- **Restart:** version ids and `created_at` are unchanged after a restart
  with no new data.
- **Behind a proxy:** with both `public_url`s set, every URL in the
  envelope and the Bundle is the public one.

## Open decisions

1. **Profile details.** Check the MADO StructureDefinitions for the exact
   canonical URLs, the must-support elements, `Endpoint.payloadType`, where
   the KOS Document Title extension goes, and how `context.related` carries
   the Study UID, before building step 4. Adjust this plan where they differ.
2. **Envelope codes.** Defaults for `type` (LOINC 18748-4 "Diagnostic
   imaging study"?), `category` and `practiceSetting`, and whether they are
   configurable. MHD deployments usually fix them per affinity domain.
3. **Retrieve Location UID.** Required config only, or generated once
   (`2.25.<uuid>`) and written to the config file by the editor or on first
   start?
4. **Superseded versions.** Keep their rows forever, or prune them after
   `retain_days` like the changes feed?
5. **Deleted studies.** A study whose instances are all deleted: mark the
   last envelope `superseded` with no replacement (as proposed), or
   `entered-in-error`?
6. **Missing Issuer of Patient ID.** The KOS format requires it. Refuse to
   build the KOS for such studies, or use a configured default issuer?
7. **KOS format in the first version.** The Content Creator must be
   *capable* of both formats. Build steps 1–6 with FHIR only first, and the
   KOS builder as a second change?

## Later (not in this plan)

- `[fhir] mode = "remote"` publishing manifests to an external MHD Document
  Recipient with Provide Document Bundle [ITI-65].
- A web viewer Endpoint (Display URL, IID) if the archive browser or a
  bundled viewer is ever exposed beyond loopback.
- ATNA audit messages and the ITI CT grouping, needed to claim the MADO
  actors formally.
- XC-WADO (cross-community retrieve) addressing.
