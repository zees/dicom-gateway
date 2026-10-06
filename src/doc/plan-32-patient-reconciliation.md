# Plan 32 — Patient management: reconcile, correct, undo

> *Status: plan written 2026-10-06; all questions answered the same day (question 3: the proposal). Built 2026-10-06: all phases (1–7). Unit and route tests; verified live on a scratch instance (verification items 1, 2, 3, 4, 5, 8; item 7 by unit test, item 9 by route test; the page in a browser and Windows not tried).*
>
> *Deviations: the journal keeps no per-instance `old_values`; undo reads the values to restore from the operation's own item in the file, which also makes it work for sequences (Other Patient IDs) byte for byte. An undone operation and its undo cancel out, so an earlier operation becomes undoable again once a later one is undone. The row of a rewritten instance is refreshed from the rewritten file's patient attributes only (one `UPDATE`), not by a full re-index. A rewrite fsyncs; ingest does not (as before). The temp file of an ingest is published with a hard link (fails if the target exists), falling back to an existence check and a rename where hard links are unsupported. Leftover temp files are removed by the startup reconcile only when older than an hour, because the reconcile runs while the frontends already accept data. The character set is never narrowed by an undo. Issuer of Patient ID is a new indexed column, filled in for older rows once by the background reconcile (`PRAGMA user_version`).*

## Motivation

The local archive takes whatever patient data the senders put in. A study
from a modality's emergency registration ("UNKNOWN^TRAUMA", a temporary ID),
a typo in a name, or a study that was filed under the wrong patient cannot be
fixed today. The only way out is to delete the study and send it again with
corrected data from outside.

Target: a **Patients** page in the admin UI where an operator can

1. **correct** a patient's demographics (name, ID, birth date, sex) across all
   of that patient's studies;
2. **merge** patient A into patient B, so A's studies carry B's identity;
3. **move** single studies from one patient to another;
4. **undo** any of these.

All three operations come down to one primitive: *set these patient
attributes on every instance of these studies*. Undo puts back the values each
instance had before.

## The core question: where does the reconciled data live?

### What the code does today

- The **files are the source of truth, and the DB is an index built from
  them.** `reconcile_with_filesystem` ([reconcile.rs](../archive/reconcile.rs))
  rebuilds a lost or empty `archive.db` from the `.dcm` files at startup. The
  delete path's ordering invariant ([delete.rs](../archive/delete.rs)) exists
  for the same reason.
- **Every retrieve reads the file.** C-GET, C-MOVE, WADO-RS (instances,
  `/metadata`, bulk data, frames), the archive browser's send and dump all go
  through `open_instance_payload` or `part10_read` on the stored file. Large
  files are streamed straight from disk (`Payload::File`), with no decode.
  Only QIDO-RS, C-FIND and FHIR answer from the DB columns.
- Patient data is **denormalized per instance**: `patient_name`, `patient_id`,
  `patient_birth_date`, `patient_sex` sit on every `instances` row. There is
  no patient table.
- The file path is `<study>/<series>/<sop>.dcm`. It does not depend on patient
  data, so rewriting a file's patient attributes never moves it.

### Option A — DB only

Update the `instances` columns and leave the files alone.

- QIDO-RS, C-FIND and FHIR show the new name, but C-GET, C-MOVE and WADO-RS
  deliver the old one. A viewer that lists "MUELLER^HANS" and opens a study
  labelled "UNKNOWN^TRAUMA" is the worst possible result for a reconciliation
  feature: it looks fixed and isn't.
- A DB rebuild (lost DB, or `reconcile_with_filesystem` on a fresh DB)
  silently reverts every correction.
- The startup reconcile skips files whose path is already indexed, so a DB
  that has drifted from its files is never noticed.

**Rejected.**

### Option B — DB + overlay on the way out

Keep the files, store the corrections in the DB, and patch each dataset as it
is retrieved.

- Every retrieve path needs the patch: DIMSE C-GET and C-MOVE, WADO-RS
  instances, `/metadata` JSON, the archive browser's send, the dump view. Each
  new path has to remember it.
- Patched instances lose the zero-copy `Payload::File` streaming, because the
  dataset has to be decoded and encoded again on every retrieve.
- Anyone who reads the archive folder directly (backup, copy to another
  system) gets the uncorrected data.
- A DB rebuild still loses the corrections, unless they are also stored
  somewhere outside the DB. Then there are two sources of truth.

**Rejected.**

### Option C — rewrite the files, record the trace in them (chosen)

Rewrite the patient attributes in every affected `.dcm` file and update its
`instances` row from the rewritten file. Record the previous values **in the
file**, in the standard place for this: the **Original Attributes Sequence**
`(0400,0561)` of the SOP Common module (PS3.3 C.12.1). Every modification
appends one item:

| Attribute | Tag | Value |
|---|---|---|
| Attribute Modification DateTime | (0400,0562) | time of the operation, **identical for all instances of one operation** (microsecond resolution), so it serves as the operation key |
| Modifying System | (0400,0563) | `DICOM Gateway <instance name>` |
| Source of Previous Values | (0400,0564) | empty (the previous values came from this file) |
| Reason for the Attribute Modification | (0400,0565) | `CORRECT` |
| Modified Attributes Sequence | (0400,0550) | one item holding the attributes **as they were before**, with their old values (an attribute that was absent is included with an empty value) |

So the answer to "does a client that receives the data get the reconciled
version, and can it see what was changed?" is **yes, in both cases.** Every
retrieve, by every protocol, delivers the corrected file. The file itself
says what was changed, when, by which system, and what the old values were.
SOP Instance, Series and Study UIDs **stay the same**. That is correct for a
demographics correction (IHE Patient Information Reconciliation keeps UIDs):
the instance is the same acquisition, filed under the right patient.

What this gives us:

- **One source of truth.** A DB rebuild re-indexes the corrected files and
  the corrections survive.
- **No retrieve path changes.** Streaming, caching and the JSON code stay as
  they are.
- **Undo can work from the file.** The last Original Attributes item holds
  the values to restore, even when the DB has been lost.

What it costs:

- Every instance of the affected studies is read and written once per
  operation. A CT of 1,500 slices means 1,500 file rewrites. That is fine for
  an operator action, but it has to run as a background job with progress.
- A crash during the operation leaves some instances done and some not. This
  is handled by the operation journal (below).

### Clients that already hold a copy

No option can change data that has already left the gateway. DICOM has no
"patient updated" notification to image consumers. IHE PIR sends HL7 ADT
messages, which only go to the Image Manager, i.e. us. What the gateway can do:

- **Change feed** (`/changes`, plan 16): a new change type `PatientUpdated`,
  written once for the old patient ID and once for the new one, with the
  study UID. A consumer that follows the feed (dicom-browser plan 41)
  re-queries both. A consumer that does not know the type should treat it
  like any unknown entry and refresh. Check what plan 41 specifies before
  naming the type.
- **FHIR subscriptions**: emit a `SubscriptionEvent` for every affected study,
  so Patient and ImagingStudy subscribers get a notification. The FHIR
  resources are derived from the DB rows, so they are correct as soon as the
  rows are.
- **Not done:** pushing the corrected instances to former recipients. The
  gateway does not record who retrieved what. Re-sending stays a manual
  action: use the archive browser's send.

## Instances sent again: accepted and dropped

A modality or another system may send an instance again after it was
reconciled: a retry, a re-send of the whole study, or a forward from a second
system. Today the archive overwrites the stored file and row
(`write_instance_file` creates the file anew, `insert_row_on` is
`INSERT OR REPLACE`). That would silently replace the correction with the
original demographics.

**Decision:** the frontends stay as they are. They accept the instance and
hand it to the backend, as they do for every backend. The **archive backend**
sees that the SOP Instance UID is already stored, drops the incoming instance
without touching the file or the row, and reports success. C-STORE answers
`0000` and STOW-RS lists the instance as stored, as if it had been written.

This applies to **every** duplicate SOP Instance UID, not only to reconciled
instances. The archive keeps what it has, so it does not have to tell
reconciled instances apart from others. Consequences:

- A sender can no longer replace an instance by sending it again. To replace
  one, delete it first (browser or DICOMweb DELETE), then send it. The
  Patients page is the way to correct patient data.
- `store_upserts_on_duplicate_sop_uid` in
  [store_tests.rs](../archive/store_tests.rs) pins the old behaviour. It is
  rewritten to assert that the first version is kept.
- **What counts as "already stored"**: an `instances` row with that SOP
  Instance UID whose file exists. A row without a file is stale (the startup
  reconcile would prune it), so the instance is stored normally. The check
  runs **before** the file is written, in `store` and in `store_batch`
  ([backend/archive.rs](../backend/archive.rs)), because writing the file is
  what would overwrite it.
- **Two copies arriving at the same time**: both pass the check, and the
  second write wins, as today. To close this, write to `<sop>.dcm.tmp` and
  rename without replacing (`link` + `unlink` on Unix, `MoveFileEx` without
  `REPLACE_EXISTING` on Windows). If the target already exists, drop the
  instance. The same temp-file write also means a crash can never leave a
  half-written `.dcm` that blocks every later copy.
- **No false "new instance" events.** The DIMSE handler
  ([handler.rs](../dimse/scp/handler.rs)) and the STOW-RS handler
  ([stow/handlers.rs](../dicomweb/server/stow/handlers.rs)) emit a
  `SubscriptionEvent` after every successful store. That event feeds the
  change log (`NewInstance`) and FHIR subscriptions. A dropped duplicate must
  not produce one. So the backend's store result gets a variant:
  `Stored | AlreadyStored`. The other backends always return `Stored`. The
  frontends emit the event only for `Stored`, and answer both as success.
- The duplicate is written to the log at `debug` level, and the Performance
  tab counts it as a store (it was a successful operation for the sender).

## The operation journal (DB)

The file holds the per-instance history. The DB holds the **operation**: what
the operator did, as a unit, so the UI can list it and undo it as a whole.

```sql
CREATE TABLE IF NOT EXISTS patient_ops (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    op_key       TEXT NOT NULL UNIQUE,   -- the Attribute Modification DateTime written into the files
    kind         TEXT NOT NULL,          -- 'correct' | 'merge' | 'move' | 'undo'
    undoes       INTEGER REFERENCES patient_ops(id),
    undone_by    INTEGER REFERENCES patient_ops(id),
    state        TEXT NOT NULL,          -- 'running' | 'done' | 'failed' | 'rolled_back'
    new_values   TEXT NOT NULL,          -- JSON: the attributes set
    summary      TEXT NOT NULL,          -- JSON: from/to patient, studies, counts — what the UI shows
    requested_by TEXT NOT NULL,          -- admin UI user name
    created_at   INTEGER NOT NULL,
    finished_at  INTEGER
);
CREATE TABLE IF NOT EXISTS patient_op_instances (
    op_id            INTEGER NOT NULL REFERENCES patient_ops(id),
    sop_instance_uid TEXT NOT NULL,
    old_values       TEXT NOT NULL,      -- JSON: the values this instance had before
    done             INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (op_id, sop_instance_uid)
);
```

If the DB is lost, the journal can be rebuilt from the files: group the
Original Attributes items by Modifying System + Attribute Modification
DateTime. This is **not part of this plan**. It is only made possible by the
`op_key` choice.

### Order of steps per instance

1. Read the file, take the current patient attributes as `old_values`, and
   record them in `patient_op_instances` (`done = 0`).
2. Write the rewritten file to `<sop>.dcm.tmp` in the same folder, fsync it,
   and rename it over the original. The rename is atomic on Linux and Windows
   (`MOVEFILE_REPLACE_EXISTING`). On Linux a retrieve streaming the old file
   keeps its inode. On Windows the rename fails while the file is open: retry
   a few times, then fail that instance.
3. In one transaction: re-extract the metadata from the new file
   (`extract_instance_metadata`), replace the `instances` row, and set
   `done = 1`.

At startup, before the existing reconcile, look for any op in `running`
state. For each one, re-index the instances recorded for it (step 3 may not
have happened) and set the op to `failed`. The UI then offers *resume*
(finish the remaining instances) or *roll back* (undo the done ones). Leftover
`*.dcm.tmp` files are deleted. `walk_dcm_files` already ignores them because
of the extension.

This also covers a gap in the existing reconcile, which never re-reads a file
whose path is already indexed. The journal makes sure a rewritten file's row
is refreshed.

## Rewriting a file without touching anything else

The gateway stores datasets verbatim and never re-encodes them. A rewrite
must keep that property. Decoding into `InMemDicomObject` and encoding again
risks changing bytes we do not own: private elements with odd VRs,
undefined-length sequences, element ordering quirks. It also holds an
entire RT Dose or CT in memory.

**Splice instead.** Walk the **top-level** elements of the dataset with the
lazy token reader that `read_sparse_dataset`
([pdu.rs](../dimse/scp/pdu.rs)) is built on, recording each element's byte
offset and length. Then write:

- the File Meta group unchanged (the SOP UIDs and transfer syntax do not
  change);
- every top-level element unchanged, byte for byte, **except**:
  - the patient attributes being set (re-encoded in the file's transfer
    syntax; inserted at the right tag position if they were absent);
  - Other Patient IDs Sequence `(0010,1002)` on a merge (see below);
  - `(0400,0561)`, either inserted, or the existing sequence with one more
    item appended;
  - a group length element `(0010,0000)` or `(0400,0000)`, if present, which
    is dropped (retired, and it would be wrong);
- everything from the first unchanged element after `(0400,0561)` to the end,
  including PixelData, copied as a raw byte range (streamed).

Refuse files whose transfer syntax is Deflated Explicit VR LE, since a splice
cannot work on the compressed byte stream. Report them and skip them. Legacy
bare-dataset files (no Part-10 header) are written back as Part-10 with the
transfer syntax that was inferred for them.

Tests decode the result with dicom-rs and compare it with the original. All
elements must be equal apart from the changed ones, and the PixelData bytes
must be identical. Test with an encapsulated JPEG, a large RT Dose, a file
with private sequences of undefined length, and a file that already has an
Original Attributes Sequence.

## Which attributes

Patient identification only. These attributes sit at top level in group 0010:

| Attribute | Tag | Notes |
|---|---|---|
| Patient's Name | (0010,0010) | |
| Patient ID | (0010,0020) | |
| Issuer of Patient ID | (0010,0021) | not indexed; carried over on a merge if the surviving patient has one (see question 3) |
| Patient's Birth Date | (0010,0030) | `patient_age` in the DB is recomputed from it on re-index |
| Patient's Sex | (0010,0040) | |
| Other Patient IDs Sequence | (0010,1002) | on **merge** and **move**, when the Patient ID changes |

**Other Patient IDs Sequence.** When an operation changes an instance's
Patient ID, the old ID is added as one item of `(0010,1002)`: Patient ID
`(0010,0020)` = the old ID, Issuer of Patient ID `(0010,0021)` = the old issuer
if the instance had one, and Type of Patient ID `(0010,0022)` = `TEXT`.
Existing items are kept; an item that already holds the same ID is not added
twice. The preview shows a checkbox for this, ticked by default. The previous
content of `(0010,1002)` goes into the Modified Attributes item like every
other changed attribute, so undo restores it exactly.

Not changed: Patient's Age (0010,1010), which is a study-level value from
the time of acquisition, and any study or series attribute.

## Undo

Undo is **a new modification**, not erasing the history. For every instance
of the op, write back its `old_values` and append another Original Attributes
item. That item holds the values being removed (the reconciled ones), with
reason `CORRECT`. The trace shows that the correction happened and was
reverted. Record the undo op with `undoes = <op>` and set `undone_by` on the
original.

**Conflict rule:** an instance can be undone only if its current values still
equal what the op set. If a later op changed the same instances, undo that op
first. The UI shows only the most recent op per instance as undoable and
explains why the others are not. Instances stored *after* the op under the
old or new ID are not part of the op, so undo does not touch them.

If the journal is gone (DB lost), offer a per-study **revert last
modification by this gateway**, which reads the values to restore from the
last Original Attributes item in each file.

## Interface: a Patients page in the admin UI

A new top-level admin page **`/patients`**, built like `/clients`
(`patients_page.rs`, `patients_routes.rs`, `assets/patients.js`). The admin
UI already has the archive store (`archive_store`, used by the subscription
routes), and it has a login and CSRF tokens. Changing patient identity
belongs behind that login. The page and its menu entry exist only with the
archive backend: a proxy gateway does not own its data.

- **Switch:** new `[archive] allow_patient_edit`, default `false`, with a
  checkbox in the config editor's archive tab. While it is off, the page is
  read-only and lists the patients.
- **Patient list**: grouped by Patient ID, with name, birth date, sex, study
  count and instance count, plus a warning marker when the studies under one
  ID disagree on name, birth date or sex. Finding these disagreements is the
  main reason to open the page. Search by ID or name. Expanding a patient
  shows their studies (date, description, modalities, instance count).
- **Actions**: *Edit* on a patient; *Merge into…* with two patients selected
  (choose which one survives, see a side-by-side diff of the values first);
  *Move to patient…* on studies selected in an expanded patient.
- Every action shows a **preview** before it runs: the studies and instance
  counts affected, old → new values, and the Other Patient IDs checkbox. It
  then runs as a background job with a progress bar.
- **History**: the journal, newest first. Each entry shows its kind, the
  from/to summary, counts, state, the admin user who ran it and the time,
  plus *Undo*, *Resume* or *Roll back* where they apply.
- **Instance view**: a link from a study to the archive browser's dump, which
  already shows `(0400,0561)`, so the trace in the file can be checked.

Write requests carry the session's CSRF header like the other admin APIs. The
open STRIDE finding about DNS rebinding on the admin UI (doc/stride item 17)
now also covers patient data; fixing it should come before this page is
switched on for an instance reachable from outside.

The archive browser stays as it is: read-only plus send and delete. It gets
no patient editing.

## Concurrency

There is no archive-level locking today (see `delete_scope`). For this plan:

- Only one patient op runs at a time (a mutex in the archive store). A second
  request gets 409.
- An instance whose SOP Instance UID is already stored is dropped on ingest
  (see "Instances sent again"), so an op can no longer have its files
  replaced from outside while it runs.
- A **delete** of a study while an op runs on it: the op skips instances
  whose file is gone and lists them in the result. The delete takes the same
  mutex for studies an op is working on, or simply waits for the op.

## Phases

1. **Keep the first copy on ingest**: the duplicate check in `store` and
   `store_batch`, the temp-file write with a non-replacing rename, the
   `Stored | AlreadyStored` result, and the frontends emitting events only for
   `Stored`. Rewrite `store_upserts_on_duplicate_sop_uid`. This phase is
   useful on its own and goes first.
2. **Splice writer** in a new `src/archive/modify.rs`: walk the top-level
   elements, replace/insert, build the Original Attributes item and the Other
   Patient IDs item, and write via tmp + rename. Unit tests as listed under
   "Rewriting a file".
3. **Journal + store API**: schema plus migration;
   `ArchiveStore::apply_patient_op(scope, new_values, kind) -> op id`,
   `undo_patient_op(id)`, startup recovery of `running` ops; one-at-a-time
   mutex; re-index the row from the rewritten file.
4. **Notifications**: `PatientUpdated` in the change log (old + new patient
   ID per study), and `SubscriptionEvent`s for the affected studies.
5. **Admin API**: `GET /api/patients` (grouped, with disagreement flag),
   `GET /api/patients/{id}/studies`, `POST /api/patients/ops` (preview with
   `dry_run`, then run → job id), `GET /api/patients/ops/{id}` (progress),
   `GET /api/patients/history`, `POST /api/patients/ops/{id}/undo|resume|rollback`.
   Behind the admin login, CSRF-checked, gated by `allow_patient_edit`.
6. **Admin page**: `/patients`, the preview dialog, the job progress bar,
   History, and the menu entry.
7. **Config + docs**: `allow_patient_edit` in config, the config editor and
   the configuration reference; a manual page (Patients page, and the changed
   behaviour for duplicates); DCS: C-STORE and STOW-RS on an existing SOP
   Instance UID; an arc42 ADR ("patient corrections rewrite the files; the DB
   is still only an index; the archive keeps the first copy of an instance");
   and a STRIDE entry (tampering with patient identity, behind the admin
   login).

## Verification

1. Send a study, then send it again with a different Patient's Name. Both
   answer success; the stored file and QIDO-RS still show the first name;
   `/changes` has `NewInstance` only for the first send. Same over STOW-RS.
2. Merge a two-study temporary patient into a real one. QIDO-RS, C-FIND and
   FHIR show only the target patient. C-GET, C-MOVE and WADO-RS (instance and
   `/metadata`) deliver the new name. The dump shows `(0400,0561)` with the
   old values and `(0010,1002)` with the old ID.
3. Send one of the merged instances again with its original demographics. It
   is accepted and the file keeps the corrected values.
4. Delete `archive.db` and restart. The corrections are still there.
5. Undo the merge. Values return, including the previous `(0010,1002)`; the
   files now carry two Original Attributes items; QIDO-RS shows two patients
   again.
6. Kill the process in the middle of a 1,500-instance op. After restart the
   op is `failed`; rows match files; resume and roll back both lead to a
   consistent result.
7. Splice round trip on a JPEG Lossless CT, a large RT Dose (streamed, memory
   stays flat), and an RT Struct with private undefined-length sequences.
   PixelData is byte-identical and all other elements are unchanged.
8. `/changes` shows `PatientUpdated` for both IDs; a FHIR Patient subscription
   fires.
9. With `allow_patient_edit = false`, every write endpoint answers 405 and the
   page is read-only. Without a login, every patient endpoint is refused.
10. Windows: rename over a file that a running C-GET has open (retry, then a
    per-instance failure, not a crash).

## Decided (2026-10-06)

1. **Location**: the admin UI, behind its login. Not the archive browser.
2. **Instances sent again**: the frontend accepts them and hands them to the
   backend as usual. The archive sees the instance is already stored, drops it
   and reports success. The file is never overwritten. This applies to every
   duplicate SOP Instance UID.
4. **Other Patient IDs on merge**: yes. The old ID goes into Other Patient
   IDs Sequence `(0010,1002)`; ticked by default.
5. **External API**: not needed. The admin page's API is enough.

## Decided later (2026-10-06)

3. **Patient identity key.** A Patient ID is only unique within the system
   that assigned it. Issuer of Patient ID `(0010,0021)` names that system
   (e.g. `HOSPITAL_A`), so `12345` from hospital A and `12345` from hospital B
   are different patients. In a multi-vendor test archive, two senders can use
   the same ID for different patients. The DB and FHIR today group by Patient
   ID alone and do not store the issuer.
   *Decided (the proposal):* keep grouping by Patient ID alone. Store the issuer in a new
   column (filled on ingest and by a re-index on upgrade) and show it on the
   Patients page. The disagreement marker then also flags one ID with
   different issuers, which is exactly the case to reconcile.
