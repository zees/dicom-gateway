# Findings — Local Archive

The local archive backend (`src/archive/`) is a SQLite database (index, subscriptions, change log) plus a filesystem tree of `.dcm` files (pixel data and the rest of the DICOM object), both stored under a single operator-configured directory. The arc42 risk register flags the archive as suitable for testing or small deployments only — see [architecture/arc42/11_risks_and_technical_debt.md](../../architecture/arc42/11_risks_and_technical_debt.md) — so the analysis here treats the archive as a *correct* component with an *operator-bounded* deployment.

Since the first version of this analysis the archive has gained three things that matter for STRIDE:

- A non-standard **delete** (`src/archive/delete.rs`), gated by `[archive] allow_delete`.
- A **change log** (`src/archive/changes.rs`) that records every store and delete.
- A **startup reconcile** (`src/archive/reconcile.rs`) that syncs the index with the files on disk in both directions.

The archive browser, which reads, deletes and sends from the archive through its own listener, is covered in [§8](08_findings_management.md).

## STRIDE Profile

| STRIDE | Dictionary refs | Manifestation in the gateway |
|---|---|---|
| Spoofing | `S1`, `S14` | The SQLite file's identity is its filesystem path. A process able to write to the archive directory can replace it, or drop `.dcm` files into the tree, which the startup reconcile then indexes as if the gateway had stored them. There is no signing and no hash-on-open. |
| Tampering | `T1`, `T2`, `T11` | SQL queries use bind parameters throughout. DICOM UIDs are passed through `sanitize_uid` before being joined into filesystem paths, which closes path traversal at the source. The archive keeps the first copy of an instance: a colliding SOP UID is answered as stored and dropped, so a sender cannot overwrite stored data (plan 32). With `allow_delete`, a token holder can remove data. |
| Repudiation | `R5` | `INSERT OR REPLACE` is used on the instance table; a re-stored object overwrites the previous one with no copy of it kept. The change log records *that* an instance was stored or deleted, but not by whom, and it is pruned by retention. |
| Information Disclosure | `I1`, `I2`, `I3`, `I21` | Both the SQLite file and every `.dcm` file are PHI at rest. File mode is inherited from the process umask; there is no explicit `chmod` in the create path. A backup taken without encryption is, in effect, a clear copy of every patient stored. |
| Denial of Service | `D2`, `D9`, `D10` | SQLite scales poorly under heavy concurrent write load (documented). The gateway has no built-in backup and no encryption-at-rest. Ransomware (`D9`) and accidental loss (`D10`) are operator concerns — and with `allow_delete` on, so is deliberate loss through the API. |
| Elevation of Privilege | `E2`, `E9` | A process with write access to the archive directory can substitute or add objects that the gateway will later serve as authoritative. Filesystem ACLs are the only barrier; the gateway does not detect tampering on read. |

## Details

### Parameterised SQL and UID sanitisation

The two classic web-app issues — SQL injection and path traversal — are addressed by construction. SQL statements use positional bind parameters; no statement builds a `WHERE` clause from formatted user input. UIDs that become file or directory names are passed through `sanitize_uid` (`src/archive/part10.rs`, used by `src/archive/ingest.rs`), which strips them to the DICOM-permitted character set before they are joined onto the archive root. This is the right way to do it, and the analysis flags it as a positive finding rather than just an absent risk.

### Overwrite semantics deserve a second look

`INSERT OR REPLACE` on the instances table and truncating writes on `.dcm` files mean that an attacker (or a misbehaving SCU) that re-stores a SOP UID can overwrite an existing object without trace. For most deployments this is the expected behaviour — the SOP UID is supposed to be unique. But an attacker who can author DICOM objects (because `[auth]` is off, or because `S18` was achieved) can use it to change the archive after the fact. `R5` and `T1` in the dictionary.

The change log now gives a partial detection signal: every store appends a row, so a store of a SOP UID that already existed shows up as a second change for the same instance. It does not record the previous content, the source AE or the token, and retention pruning removes old rows. A dedicated `warn` log line on overwrite, with the previous and new source, would still be the simple, explicit signal.

### Delete is irreversible

With `[archive] allow_delete = true`, the DICOMweb `DELETE` routes and the archive browser remove studies, series or instances. Files are unlinked first, then index rows; the startup reconcile relies on that order, and would otherwise bring deleted instances back. There is no soft delete, trash or retention hold. The switch is off by default, which is the right default. With it on, every token holder — or everyone, without `[auth]` — has permanent delete rights over every patient (`T1`, `D10`). The change log records deletions, which is useful for a client that mirrors the archive, but it is not an audit record. With `[atna.audit]` or `[atna.repository]`, each delete is also an ATNA Instances Accessed (delete) record naming the caller and the patient ([§9](09_recommendations.md), item 8).

### Startup reconcile trusts the directory

On startup, `reconcile` re-indexes any `.dcm` file without a row and prunes any row without a file. This makes the archive robust against a lost or stale database. It also means the directory, not the database, is the source of truth. Anyone who can write into the archive tree can add objects that the gateway will serve after the next restart, with no ingest path, no auth check and no change-log entry for the injection itself (`S1`, `E2`). Filesystem permissions are the only control, which makes the next point more important.

### Filesystem mode is umask-dependent

The archive directory is created with `std::fs::create_dir_all`, which respects the process umask but does not explicitly set a mode. On a default Linux umask (`022`), the resulting directory and the files inside it are world-readable. On Windows under LocalSystem, the parent directory's ACL determines the result; LocalSystem-owned files placed in user-writable directories may be readable by any local user depending on inherited ACLs.

The DIMSE retrieve cache ([§3](03_findings_dimse.md)) does set mode `0700` on its directory on Unix, which shows the pattern the archive root should follow. For `I1`, `I2`, and `I3`, the install procedure should explicitly set restrictive permissions on the archive root and require the gateway process user to own it. See [§7](07_findings_platform.md) for the deployment-side concerns.

### No encryption-at-rest, no integrity tag

The gateway treats the archive as a trusted store. There is no application-level encryption, no per-object MAC, and no signed manifest. Confidentiality at rest is entirely a property of the filesystem. For deployments where the gateway host might be backed up to media that leave the controlled environment, encryption-at-rest is the operator's responsibility — typically via full-disk encryption or filesystem-level encryption — and this should be called out in deployment guidance.

### Subscriptions table holds Bearer-bearing endpoints

As noted in [§5](05_findings_fhir.md), the `fhir_subscriptions` table stores subscription endpoints and operator-supplied headers verbatim. Where those headers carry a `Authorization: Bearer …` value, the SQLite file is the long-lived store of that credential.

---

[← Findings — FHIR](05_findings_fhir.md) | Next: [Findings — Platform →](07_findings_platform.md)

### Patient editing (plan 32)

With `[archive] allow_patient_edit = true`, the admin UI's Patients page rewrites patient identity in stored files: name, ID, issuer, birth date and sex of every instance of the chosen studies. This is tampering by design, so it sits behind the admin login and CSRF token and is off by default. Every change records the previous values, the time and the modifying system in the file's Original Attributes Sequence, and the operator's account in the `patient_ops` journal, so a change is attributable and reversible (`T1`, `R5`). The journal lives in the database only; a rebuilt index keeps the trace in the files but not who made the change. Without admin accounts (loopback-only admin UI), the journal records no user. The open DNS-rebinding finding on the admin UI ([§8](08_findings_management.md)) now also covers this page; fix it before switching patient editing on for an instance reachable from outside.

### Queries that read files (plan 37)

An instance-level C-FIND or QIDO-RS search on an attribute without a column reads the matching instances' files, and keeps what it read in the `instance_attrs` table. A query therefore now costs file I/O chosen by the client. This is bounded by the scope rule: such a query must name one Series or SOP Instance UID, so one query reads at most the files of one series, once — later queries on the same attributes come from the database. A client can still make the gateway read every header of a series per distinct attribute it asks for, which is no more than a `/metadata` request of the series costs (`D2`).

The cache is bounded too: an element over 64 KB is never kept, so the table grows by at most the number of instances × attributes queried × 64 KB, and in practice by far less. Its rows are copies of PHI from the files and sit in the same database file, under the same protection (`I1`). They are dropped with the instance and on every patient change, so a corrected name does not linger in the cache. Keys the archive cannot answer correctly are refused rather than ignored, which closes a class of silently wrong answers rather than opening a risk.
