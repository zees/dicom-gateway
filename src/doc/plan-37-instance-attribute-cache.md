# Plan 37 — Instance-level queries on any attribute, extracted on demand

> *Status: built 2026-10-12, all seven phases; unit tests and a live check on a scratch archive (findscu, curl: verification steps 1, 3, 8, 9, 10) pass. Open points decided the same day: unsupported matching keys are refused at STUDY and SERIES level too; patient and study attributes at IMAGE level are read from the file; the size cap stays a constant and only limits what is cached (larger elements are read from the file on every query); ReferringPhysicianName and Performed Procedure Step Start Date/Time get columns instead of being refused. The proposals below were built as written. Beyond the plan: query-model attributes (Instance Availability, Retrieve AE Title, the related counts) are never read from files; a sequence key with more than one item is refused; PatientID is also returned at IMAGE level from its column.*
>
> *Follow-up 2026-10-13: the Performance tab listed QIDO-RS instance searches as unusually slow. Bits Allocated sent every plain instance search through the extended path (§3, last paragraph), and `cached_attrs` looked the cache up once per instance rather than once per query as step 4 says. Number of Frames and Bits Allocated now have columns (§3c), and the cache lookup is one query per batch of 500 instances.*

## Motivation

An IMAGE-level query against the archive backend can only use the attributes the `instances` table has a column for. Matching works on six keys (Study, Series and SOP Instance UID, SOP Class UID, Instance Number, Patient ID). Returning works for those plus a fixed list of RT attributes (Dose Type, Structure Set Label, RT Plan Label, …). Every other key is dropped without notice:

- C-FIND: the key is ignored when matching and missing from the responses. A query for the RT Doses that reference structure set X, via Referenced RT Structure Set Sequence (300C,0060) > Referenced SOP Instance UID, returns every RT Dose in the series. The client cannot tell.
- QIDO-RS: only SOPClassUID, SOPInstanceUID and InstanceNumber are parsed. Anything else, including `includefield`, is lost.

Instance-level queries are rare, so a table holding every attribute of every instance is not worth it. Instead, an attribute is read from the file the first time a query needs it and kept in the database. The next query on that attribute for that instance is answered from the database.

## Decisions (2026-10-12)

| Topic | Decision |
|---|---|
| Extraction | **On demand**, at query time, from the stored file; the result is kept per instance and attribute |
| Scope rule | Keys outside the fixed columns (“extended keys”) are only served when the query names a **SeriesInstanceUID or SOPInstanceUID** (single value, no wildcard). Instance attributes make no sense on study or patient scope |
| Rule and cache | The rule applies **whether or not the values are cached**, so the same query always gets the same answer, independent of what was queried before |
| Rule broken | The query is **refused**, not answered without the key: C-FIND `0xC000` with an Error Comment, QIDO-RS 400. Both name the key and the rule |
| Backends | **Archive only.** DIMSE and DICOMweb relay backends pass the identifier on to the PACS as today |
| STUDY and SERIES level | **Matching keys the archive cannot match on are refused** there too (no on-demand extraction at these levels). Unsupported *return* keys stay omitted from the response, as PS3.4 allows: the QIDO-RS frontend always requests some (InstanceAvailability, NumberOfStudyRelated…), so refusing them would break every study search |
| Patient and study attributes at IMAGE level | PatientName, StudyDate etc. at IMAGE level are **extended keys, read from the file**, not mapped onto the existing columns. One rule for every key outside `find_instances` |
| Size cap | **64 KB per cached element, a constant** in the code, not configuration. It limits what is **stored**, never what can be queried |
| ReferringPhysicianName, PerformedProcedureStepStartDate/Time | **Supported as matching keys** through new columns, so the refusal rule does not hit them. PS3.18 lists them as QIDO-RS matching attributes (study and series level); the QIDO-RS frontend already accepts the first two but the archive ignores them today |

Proposed in this plan, to be confirmed:

| Topic | Proposal |
|---|---|
| What is cached | The **whole top-level element**, not the requested path. Caching all of (300C,0060) answers later queries on any key inside it |
| Absence | Cached too (a row without a value), so an attribute an instance lacks is not looked for again |
| Oversized elements | Larger than the cap (ROI Contour Sequence on an RTSTRUCT, Beam Sequence on a VMAT RTPLAN): **answered from the file on every query, never cached**. The scope rule keeps that to the files of one series |
| Bulk | Pixel Data and other bulk elements are refused as extended keys. Bulk values nested in a cached sequence are returned empty |
| Missing QIDO routes | `/studies/{study}/instances` and `/instances` stay out of this plan. They would only serve the fixed columns; a separate gap |

## Design

### 1. Cache table

```sql
CREATE TABLE IF NOT EXISTS instance_attrs (
    sop_instance_uid TEXT    NOT NULL,
    tag              INTEGER NOT NULL,   -- (group << 16) | element, top level only
    value            BLOB,               -- NULL: the instance has no such element
    file_size        INTEGER NOT NULL,   -- instances.file_size when extracted
    PRIMARY KEY (sop_instance_uid, tag)
);
```

- `value` is a one-element dataset, Explicit VR Little Endian, text in UTF-8 (`ISO_IR 192`). dicom-rs decodes to UTF-8 on read, so this round-trips without charset loss, and the existing `declare_charset_if_non_ascii` handles the response.
- `file_size` is a backstop against file changes the gateway did not make. A row whose `file_size` differs from `instances.file_size` counts as missing and is extracted again.
- Added in `schema.rs` next to the other `CREATE` statements. A new table, so no migration.

### 2. Invalidation

All of an instance's rows are deleted wherever its file or index row changes:

- `insert_row` (`INSERT OR REPLACE`: the same SOP Instance UID stored again);
- `delete_instance` and `delete_scope`;
- the patient operation update (`patients.rs`, the `UPDATE instances SET patient_name …`), since the file is rewritten;
- `modify::rewrite` callers;
- startup reconcile, where it re-indexes or drops a row.

One helper, `ArchiveStore::forget_attrs(conn, sop_uid)`, called inside the same transaction as the change.

### 3. Query flow (archive backend, IMAGE level)

In `backend/archive.rs::find` and `archive/cfind.rs`:

1. **Split the identifier.** Fixed keys are the columns `find_instances` filters on or returns today. Mechanics are Query/Retrieve Level and Specific Character Set. Every other top-level element is an extended key: with a value it is a matching key, empty it is a return key. A sequence with an item holding a value is a matching key on the sequence.
2. **Check the scope rule** if there are any extended keys: SeriesInstanceUID or SOPInstanceUID present, a single value without `*` or `?`. Also check bulk and binary-VR matching keys (step 6). Refuse otherwise (§4).
3. **Run the existing SQL** with the fixed filters. These are the candidates.
4. **Fill the cache.** One query loads `instance_attrs` for the candidates and extended tags. For each candidate missing a tag (or with a stale `file_size`), `part10_read::read_metadata` reads the file once. It stops before the pixel data and does not read bulk values. Every missing extended tag of that instance is taken from the result and written in one transaction per batch of instances. An element over the cap is used for this query only and not written, so the next query reads the file again.
5. **Match in Rust** on the cached elements. This is not SQL: the nested structure is easier to match in code.
6. **Build the responses** from the fixed columns as now, plus each extended return or matching key.

Matching rules for extended keys (PS3.4 C.2.2.2):

- single value, wildcard (`*`, `?`) and universal (empty) matching, on string VRs;
- range matching on DA, TM and DT, reusing the logic of `add_range_filter`;
- list-of-UID matching (`\`-separated) on UI;
- sequence matching (C.2.2.2.6): an instance matches if **any one item** of its sequence matches **all** the keys in the query's item, recursively;
- binary VRs (US, SS, FL, FD, OB, …) are return keys only. A value on one is refused.

What the response carries for an extended key:

- a plain element: its value, or empty if the instance has none;
- a sequence: each item cut down to the keys of the query's item, recursively. An empty query item returns the items whole, whatever their size.

Two queries that miss on the same instance at the same moment both read the file. Their writes are identical and `INSERT OR REPLACE` makes that harmless.

PS3.18 makes Bits Allocated (and Number of Frames, Instance Availability) default return attributes of a QIDO-RS instance search, and `instance_return_attrs` requests Bits Allocated. It has no column, so the first QIDO-RS instance search of a series reads the header of every instance in it; later searches are answered from the cache. A viewer such as OHIF fetches the series' metadata right after, which reads the same headers anyway. If the first search turns out slow on large series, a `bits_allocated` column filled at ingest and by the startup reconcile is the fix. *(It did: see §3c.)*

### 3c. Columns for the QIDO-RS default instance return keys (follow-up)

Viewers send an instance search for every series they open, so the extended path was not rare: each one read the series' headers once, then looked every instance up in `instance_attrs`. The Performance tab showed these searches at more than twice the median QIDO-RS time.

| Column | Attribute | Returned as |
|---|---|---|
| `number_of_frames` | (0028,0008) | IS |
| `bits_allocated` | (0028,0100) | US |

- Filled at ingest like `rows` and `cols`, `''` when absent. Both are in `IMAGE_COLUMN_RETURN_KEYS`, so as empty return keys they take neither the file path nor the scope rule. A value on Number of Frames is still matched from the file; one on Bits Allocated is still refused (binary VR).
- `instance_return_attrs` also requests Number of Frames, the other PS3.18 default.
- **Backfill:** `backfill_matching_keys` became `backfill_columns`, which fills all five plan 37 columns in one pass over the files (rows where `referring_physician_name` or `bits_allocated` is NULL) and raises `user_version` to 3. A database at version 2 reads its files once more, for the two new columns; one older than that reads them once, not twice.
- `cached_attrs` loads the cache for the candidates in one query per 500 instances (`CACHE_LOOKUP_BATCH`, under SQLite's oldest parameter limit), as step 4 specified.

### 3a. STUDY and SERIES level

`find_studies` and `find_series` get the same identifier split, without the cache:

- a key with a value that the level's SQL does not filter on is refused with `BadQuery` (`(0008,0090) cannot be matched at STUDY level`);
- an empty key the level does not return is left out of the response, as now.

### 3b. New columns for standard matching keys

Two keys the QIDO-RS frontend accepts today are ignored by the archive: ReferringPhysicianName on the study route and PerformedProcedureStepStartDate on the series route. A search on either returns everything. Under §3a they would be refused; instead they become real matching keys:

| Column | Attribute | Level | Matching |
|---|---|---|---|
| `referring_physician_name` | (0008,0090) | STUDY | single value, wildcard (like PatientName) |
| `pps_start_date` | (0040,0244) | SERIES | range (like SeriesDate) |
| `pps_start_time` | (0040,0245) | SERIES | range (like SeriesTime) |

- Filled at ingest: `InstanceMetadata`, `extract_instance_metadata` and `insert_row` get the three fields; `MIGRATE_ADD_COLUMNS` adds the columns.
- Added to `CfindFilters`, `cfind_to_archive_filters`, `find_studies` / `find_series` (filter, and `MAX()` in the select), the row structs and the response builders, so they can also be returned.
- QIDO-RS: `SeriesQueryParams` gets `PerformedProcedureStepStartTime` (`00400245`); the identifier builders already pass the other two.
- **Backfill** for instances stored before the columns existed: once per database at startup, after the reconcile, in the same way as `backfill_issuer` (`reconcile.rs`). It reads each older row's file and fills the three columns, then raises `PRAGMA user_version` so it never runs again. An absent attribute is stored as `''`, not NULL, so the backfill can tell “not read yet” from “not in the file”. A large archive reads every file once here; the log reports the count and the duration.

### 4. Refusals

A new `GatewayError::BadQuery(String)`:

- C-FIND: `handle_cfind` maps it to `0xC000` (Unable to process) and sends Error Comment (0000,0902) with the message. `build_cfind_rsp_command` gets an optional comment parameter. Other C-FIND errors keep `0xC000` without a comment, as now.
- QIDO-RS: `IntoResponse` maps it to 400 with the message as the body.
- `from_backend` passes it through like `NotFound`.

Messages name the key and the reason, e.g. `(300C,0060) needs SeriesInstanceUID or SOPInstanceUID in the query`, `(7FE0,0010) is bulk data and cannot be queried`.

### 5. QIDO-RS parameters

`InstanceQueryParams` lists its keys. Every unknown parameter is dropped. On the instance route the raw query string is parsed in addition:

- `limit`, `offset`, `fuzzymatching` and the fixed keys as now;
- any other parameter, as keyword (dictionary lookup) or 8 hex digits, and with dotted paths (`300C0060.00081155=1.2.3`), becomes a matching key in the identifier. A dotted path becomes a sequence with one item;
- `includefield=<tag or path>` becomes an empty return key. `includefield=all` adds nothing beyond the defaults (it would mean every attribute of every instance);
- an unknown keyword gives 400.

`serde(flatten)` with `serde_urlencoded` does not combine with the typed `limit: Option<usize>` fields, hence the separate parse of the raw query string.

The study and series routes parse the raw query string the same way, so an unknown matching key there reaches the identifier and is refused (§3a) instead of being dropped by serde.

## Phases

1. `instance_attrs` table, `forget_attrs`, the invalidation calls (§2), unit tests: rows go when an instance is stored again, deleted, renamed by a patient operation.
2. Identifier split, scope rule, `BadQuery` with C-FIND Error Comment and QIDO 400. Unit tests for the rule (series present, SOP present, study only, wildcard series → refused), and that refusal does not depend on the cache. Refusal of unsupported matching keys at STUDY and SERIES level (§3a); unsupported return keys there still answered.
3. New columns (§3b): ingest, filters, responses, QIDO-RS parameter, backfill. Unit tests: match and range on each, backfill fills older rows once and only once.
4. Extraction and cache fill from `read_metadata`; absence rows; size cap; `file_size` check.
5. Matching (single, wildcard, range, UID list, sequence) and response trimming, with unit tests on synthetic datasets.
6. QIDO-RS raw parameter parsing, dotted paths, `includefield`.
7. Docs: manual (archive backend, query support and the scope rule), DICOM Conformance Statement in `doc/dcs` (archive C-FIND keys, the refusal), arc42 (archive section, an ADR for on-demand extraction), STRIDE (a query now reads files: bounded by the scope rule; the size cap bounds how far the cache can grow).

## Verification

Synthetic data: one study with a CT series (100 images), one RTSTRUCT, one RTPLAN, and three RT Doses in one series, two referencing the structure set and one referencing another.

1. C-FIND IMAGE, Study + Series UID + (300C,0060) with Referenced SOP Instance UID = the structure set: two matches, each carrying (300C,0060) with only Referenced SOP Instance UID in its item.
2. The same query again: same result, no file reads (counted in a test hook, and visible as zero file time in the Performance tab).
3. Same query with Study UID only: `0xC000` with the Error Comment, also after step 2 filled the cache.
4. (300C,0060) as an empty return key: all three doses, the whole sequence each.
5. An attribute none of the doses have, e.g. Referenced RT Plan Sequence on a dose without one: no match on a value, empty on return; a second query reads no file.
6. Store one dose again with a different reference: the next query sees the new value. Patient rename of the study: the cache rows of all its instances are gone.
7. ROI Contour Sequence on the RTSTRUCT as a return key: returned in full, no `instance_attrs` row written; the same query again reads the file again. Pixel Data as a key: refused.
8. QIDO-RS `…/instances?300C0060.00081155=<uid>&includefield=300C0002` returns the two doses with both attributes. `?NoSuchKeyword=1` returns 400.
9. STUDY level: a C-FIND with a value on a key the archive has no column for, e.g. InstitutionName = `X*`, is refused with an Error Comment. A C-FIND and a QIDO-RS study search with the usual return keys (including InstanceAvailability and the counts) still succeed.
10. `GET /studies?ReferringPhysicianName=Smith*` returns only Smith's studies; `GET /studies/{uid}/series?PerformedProcedureStepStartDate=20260101-` only the series started since then. After the backfill on a copy of an older archive database, the same holds for instances stored before the upgrade.
11. IMAGE level with PatientName = `Doe*` and a Series UID: matched from the files, cached.
12. Live, on a scratch archive instance: the same queries with `findscu` (DCMTK) and `curl`.

## Open points

- **Other PS3.18 matching keys** without a column: at series level Request Attribute Sequence > Scheduled Procedure Step ID / Requested Procedure ID. They are refused under §3a until someone needs them.
- ~~**First QIDO-RS instance search per series** reads every header because of Bits Allocated (§3). Measure on a large CT series; add a column if it is slow.~~ Done 2026-10-13 (§3c).
- **The Performance tab** compares every QIDO-RS search with one median, whatever the level. Instance searches return more rows than study searches and can still stand out. Recording the query level on the operation and grouping by it would fix that.
- **Clients that send generous identifiers** with values on keys the archive cannot match at STUDY/SERIES level now get a refusal instead of an over-broad answer. Watch the logs after rollout for clients that relied on that.
- **Archive browser and FHIR** use `find_instances` directly and are unaffected.
