# Plan 45 — IHE profiles: WIA, Storage Commitment, MPPS

> *Status: **planned 2026-10-29**, nothing built. Part A is a check and a
> document; parts B and C are code. The profile details below come from
> the IHE WIA wiki page and supplement, the IHE-RO minutes and DICOM PS3.4
> as known; every requirement marked "to check" has to be read from the
> current supplement before it is claimed (as plan 43, open decision 1).*

## Context

The gateway has no IHE Integration Statement. Plan 43 adds ATNA Secure
Application. The question was which other profiles the existing code
already meets without having been built for them, and what is missing for
the two DIMSE services modalities most often expect from an archive:
Storage Commitment and Modality Performed Procedure Step (MPPS).

Findings:

| Profile | Actor | Verdict |
|---|---|---|
| ATNA | Secure Application | plan 43; Audit Record Repository after plan 44 part B |
| WIA (Web-based Image Access) | Imaging Document Responder (QIDO-RS, RAD-129) | **claimable** after part A's check |
| WIA | Imaging Document Source (WADO-RS, RAD-107) | **claimable** after part A's check |
| WIC (Web Image Capture) | receiver of STOW-RS | not claimed: a stretch for this product |
| IHE-RO | Archive | not claimed: the revised content profiles (BRTO-II) dropped the Archive actor in favour of a transport profile; unclear what remains |
| SWF.b | Image Manager / Image Archive | **not met**: no Storage Commitment, no MPPS, no HL7 v2 (parts B, C and *Beyond*) |
| XDS-I.b, MHD-I | Imaging Document Source | not met; MADO (plan 42) is the route |
| IOCM, PIR | Image Manager | not met: no rejection-note processing, no HL7 patient updates |

**DICOMweb ↔ DIMSE translation.** No IHE profile defines a translating
actor. IHE specifies interfaces, not what is behind them, and WIA says so
explicitly: it is "neutral about backend image sharing infrastructure".
So the gateway claims WIA's server actors at its DICOMweb frontend in
both modes; in gateway mode the DICOM Conformance Statement says how the
requests reach the backend. DICOM PS3.2 Annex N's service-to-AE table is
the place to show both sides.

---

## Part A — WIA claim and the Integration Statement

### A1. Check WIA against the supplement

Read the current WIA supplement (Rev 1.3 TI or later), Volume 1 actor
requirements and Volume 2 RAD-129 / RAD-107, and record for each item
whether the gateway meets it, in archive mode and in gateway mode with a
DICOMweb and with a DIMSE backend. To check:

- **RAD-129 QIDO-RS Query:** the required query levels (study, series,
  instance; all-series and all-instances forms), the matching keys and
  return attributes the Responder must support, `includefield`, `limit` /
  `offset`, fuzzy matching, the media types (`application/dicom+json`
  required; `multipart/related; type="application/dicom+xml"`?).
  Gateway mode with a DIMSE backend: return keys C-FIND cannot deliver
  (`includefield=all`) and how the gateway answers them.
- **RAD-107 WADO-RS Retrieve:** which resources are required (instances,
  metadata, bulk data, frames, rendered), transfer syntaxes and the
  `Accept` negotiation, bulk data URIs in metadata. Gateway mode with a
  DIMSE backend: metadata and frames are produced from C-GET (or C-MOVE)
  results; check the attribute cache (plan 37) and the retrieve cache.
- **Groupings and security:** whether WIA requires ATNA grouping (plan 43
  covers it) or IUA for authorisation (the gateway's JWTs are not IUA
  tokens; plan 07).
- **Options** WIA defines for the Responder and Source, and which apply.

Fix small gaps found here as their own changes; anything larger becomes a
step of its own.

**Done when:** a table, item by item, with the mode it holds in and the
code or test that shows it.

### A2. Integration Statement

New page `doc/dcs/ihe_integration_statement.md`, linked from the DCS:

- vendor, product, version, date, contact;
- the claims, each with its mode condition:

| Profile | Actor | Options | Condition |
|---|---|---|---|
| ATNA | Secure Application | STX: TLS 1.2 floor using BCP195; ATX: TLS Syslog; ATX: UDP Syslog | option names to check (plan 43, open decision 1) |
| WIA | Imaging Document Responder | per A1 | archive mode; gateway mode as A1 found |
| WIA | Imaging Document Source | per A1 | archive mode; gateway mode as A1 found |
| SWF.b | (none) | | listed under *not claimed*, with the reason |

- links to the DICOM Conformance Statement and the FHIR
  `CapabilityStatement`.

Added rows when built: Storage Commitment and MPPS as DICOM services in
the DCS (they are not an IHE actor on their own), ATNA Audit Record
Repository after plan 44 part B, MADO after plan 42.

---

## Part B — Storage Commitment (Push Model)

### What PS3.4 Annex J asks of the SCP

- SOP Class `1.2.840.10008.1.20.1`, well-known SOP Instance
  `1.2.840.10008.1.20.1.1`.
- The SCU sends **N-ACTION-RQ** (Action Type ID 1) with a Transaction UID
  (0008,1195) and a Referenced SOP Sequence (0008,1199) of SOP Class /
  SOP Instance UID pairs. The SCP answers N-ACTION-RSP at once: success
  means "request accepted", not "committed".
- Later the SCP sends **N-EVENT-REPORT-RQ**: Event Type ID 1 when all
  instances are committed, 2 when some failed. It carries the Transaction
  UID, the Referenced SOP Sequence of the committed ones, and a Failed SOP
  Sequence (0008,1198) with a Failure Reason (0008,1197) per instance:
  `0112` no such object instance, `0110` processing failure, `0119` class
  / instance conflict, `0122` SOP class not supported, `0213` resource
  limitation, `0131` duplicate transaction UID.
- The report goes on the same association if the SCU still has it open,
  otherwise on a **new association initiated by the SCP** to the SCU's AE,
  with SCP/SCU role selection so that the initiator acts as Storage
  Commitment SCP.
- Committing means taking responsibility for safekeeping: the DCS states
  how long committed instances are kept and what happens on deletion.

### B1. Archive mode

- **Accept the SOP class** in `accepted_abstract_syntaxes`
  ([handler.rs](../dimse/scp/handler.rs)) behind a new `DimseService`
  (`storage_commitment`), so `disabled_services` and the editor switch it
  off like the others.
- **Dispatch DIMSE-N.** The handler aborts every unknown command field
  today (`AssocMessage::Unknown`). Add N-ACTION-RQ (`0130H`) and, for B3,
  N-EVENT-REPORT-RSP (`8100H`); other DIMSE-N keep the abort.
- **Durability first.** Ingest writes instance files without `fsync`, and
  the index runs `synchronous=NORMAL`. A commitment needs both on disk:
  before the report, `sync_all` each file (or the directory batch) and run
  a checkpoint; or switch ingest to fsync when commitment is enabled. The
  measurement decides which.
- **Check each instance** with `Archive::is_stored` plus the SOP Class
  stored for it (`0119` on a mismatch).
- **Pending transactions** in a new SQLite table (transaction UID, calling
  AE, peer address, the requested pairs, received at, state), so a restart
  finishes them instead of losing them. A repeated transaction UID still
  pending gets `0131`.

### B2. Sending the report

- On the same association when it is still open and the report is ready
  within a short wait (configurable, default a few seconds), as many
  modalities expect.
- Otherwise a new association to the calling AE. Address from
  `move_destinations` by AE title (host, port, TLS settings), so plan 43's
  strict mode applies unchanged. An AE with no entry: the transaction stays
  pending with an error, shown in the admin UI, and a `warn!`.
- Retries with backoff for a configurable time, then the transaction is
  marked failed.

### B3. Gateway mode

- **DIMSE backend:** forward the N-ACTION to the PACS with the same
  Transaction UID, after the forwarded C-STOREs have completed on the
  backend (with plan 39's quick acknowledgement they may still be queued).
  The PACS reports back to the gateway's calling AE, so the gateway's
  listener must accept an N-EVENT-REPORT-RQ as Storage Commitment SCU
  (role selection) and relay it, by Transaction UID, to the original
  requester as in B2.
- **DICOMweb backend:** DICOMweb has no commitment. The gateway reports an
  instance as committed when the backend has acknowledged it in a STOW-RS
  response (`ReferencedSOPSequence`), or when a QIDO-RS instance query
  finds it. That is "the PACS accepted it", weaker than a commitment; the
  DCS says so, and a setting can refuse commitment in this mode instead.

### B4. Audit and UI

- Audit: an N-ACTION does not transfer instances; to check whether PS3.15
  expects an event for it. The report on a new association is a
  connection like any other (node authentication alerts apply).
- Admin UI: pending and failed transactions on the dashboard; the switch in
  the DIMSE section of the editor; the move destination used for reports.

**Done when:** a DCMTK `storescu` + `stgcmtscu`-style client (or a
pynetdicom script) gets Event Type 1 for stored instances and 2 with
`0112` for a missing one, on the same association and on a new one; a
restart between request and report still delivers it; a repeated pending
UID gets `0131`; in gateway mode with a DIMSE backend the PACS's report
reaches the original requester.

---

## Part C — Modality Performed Procedure Step (MPPS)

### What PS3.4 Annex F asks of the SCP

- SOP Class `1.2.840.10008.3.1.2.3.3`.
- **N-CREATE-RQ** creates the step with status `IN PROGRESS`; the SCU
  usually supplies the SOP Instance UID. Attributes include patient
  identification, the Scheduled Step Attributes Sequence (0040,0270:
  Study Instance UID, Accession Number, Requested Procedure ID, Scheduled
  Procedure Step ID), PPS ID, start date and time, station AE, modality.
- **N-SET-RQ** updates it; the final N-SET sets `COMPLETED` or
  `DISCONTINUED` and carries the Performed Series Sequence (0040,0340)
  with the series and the instances made. After a final status the step
  cannot be changed again (the SCP refuses further N-SETs).
- Which attributes N-CREATE and N-SET may carry, and the SCP's checks, are
  PS3.4 F.7 tables; to check while building.

### C1. Archive mode

- Accept the SOP class behind a `DimseService::Mpps`; dispatch N-CREATE-RQ
  (`0140H`) and N-SET-RQ (`0120H`).
- Store each step in a new table (SOP Instance UID, status, patient ID,
  study UID, accession, times, the raw data set as last set), and keep the
  data set history so an N-SET can be validated against the rules above.
- **Use it**, otherwise there is no reason to accept it:
  - on `COMPLETED`, compare the Performed Series Sequence with what the
    archive holds and show missing instances (the Image Manager's
    "all images arrived" check);
  - on `DISCONTINUED`, show the reason code (e.g. wrong worklist entry
    selected), which may mean the images belong to another patient;
  - an entry in the changes feed (plan 16) and on the patient and study
    pages of the admin UI.

### C2. Gateway mode

- **DIMSE backend:** forward N-CREATE and N-SET unchanged, same SOP
  Instance UID, and relay the responses. The gateway may keep its own copy
  for the UI.
- **DICOMweb backend:** no MPPS in DICOMweb. UPS-RS is a different
  service, not a substitute. Store locally (C1) and say in the DCS that the
  backend never sees the step; or refuse the SOP class in this mode.

### C3. Audit

- An MPPS carries patient data. PS3.15 has a Procedure Record event
  (create / update); to check whether it is the right one for an
  MPPS received, and add it at the N-CREATE and N-SET handlers.

**Done when:** an N-CREATE then N-SET `COMPLETED` from a pynetdicom
client is stored, a further N-SET is refused, the missing-instance check
lists an instance named in the Performed Series Sequence but never stored,
and in gateway mode with a DIMSE backend the PACS receives both messages.

---

## Beyond: what SWF.b would still need

Storage Commitment and MPPS are necessary for the SWF.b Image Manager /
Image Archive, not sufficient. To check against RAD TF-1 / TF-2, but as
known it also needs:

- HL7 v2.5.1 Patient Update and Procedure Update from the Order Filler
  (RAD-12, RAD-13), applied to stored studies (merge, demographics,
  procedure changes). Plan 32 does patient reconciliation by hand, not
  from HL7.
- Images Availability Query (RAD-11) for the Order Filler.
- MPPS as received from the PPS Manager, and the Creator PPS transactions.

That is an HL7 v2 interface the gateway does not have; out of scope here.

## Order

1. A1, then A2: no code, and the Integration Statement is useful at once.
2. B1 + B2 (archive mode), then C1.
3. B3 and C2 (gateway mode), DIMSE backend first.

## Open decisions

1. **Durability for commitment.** fsync every ingested file always, only
   when commitment is enabled, or only at commitment time?
2. **Commitment with a DICOMweb backend.** Approximate it from STOW-RS /
   QIDO-RS (proposed), or refuse it?
3. **MPPS with a DICOMweb backend.** Store locally only, or refuse?
4. **Report address.** `move_destinations` (proposed), or a separate
   `[[storage_commitment.peers]]` list?
5. **Deletion of committed instances.** Refuse a DELETE of an instance
   committed within N days, or only document that `allow_delete` breaks the
   commitment?
