# Findings — Local Archive

The local archive backend (`src/archive/`) is a SQLite database (metadata, subscriptions) plus a filesystem tree of `.dcm` files (pixel data and the rest of the DICOM object), both stored under a single operator-configured directory. The arc42 risk register flags the archive as suitable for testing or small deployments only — see [architecture/arc42/11_risks_and_technical_debt.md](../../architecture/arc42/11_risks_and_technical_debt.md) — so the analysis here treats the archive as a *correct* component with an *operator-bounded* deployment.

## STRIDE Profile

| STRIDE | Dictionary refs | Manifestation in the gateway |
|---|---|---|
| Spoofing | `S1`, `S14` | The SQLite file's identity is its filesystem path. A process able to write to the archive directory can replace it. There is no integrity check (no signing, no hash-on-open) — the gateway trusts the file it opens. |
| Tampering | `T1`, `T2`, `T11` | SQL queries are parameterised throughout `src/archive/store.rs` (rusqlite `?N` bind parameters). DICOM SOP/Series/Study UIDs are passed through `sanitize_uid` before being interpolated into filesystem paths, which closes path-traversal at the source. Files are written with `std::fs::write` (truncating, not appending), so a colliding SOP UID overwrites silently — see Repudiation below. |
| Repudiation | `R5` | `INSERT OR REPLACE` is used on the instance table; a re-stored object overwrites the previous one with no historical trace. The on-disk `.dcm` file is overwritten the same way. There is no per-row audit column and no append-only journal independent of SQLite's WAL. |
| Information Disclosure | `I1`, `I2`, `I3`, `I21` | Both the SQLite file and every `.dcm` file are PHI at rest. File mode is inherited from the process umask; there is no explicit `chmod` in the create path. A backup taken without encryption is, in effect, a clear copy of every patient stored. |
| Denial of Service | `D2`, `D9`, `D10` | SQLite scales poorly under heavy concurrent write load (documented). The gateway has no built-in backup, no encryption-at-rest, and therefore no encryption-key management — ransomware (`D9`) and accidental loss (`D10`) are entirely operator concerns. |
| Elevation of Privilege | `E2`, `E9` | A process with write access to the archive directory can substitute or modify objects that the gateway will later serve as authoritative. Filesystem ACLs are the only barrier; the gateway does not detect tampering on read. |

## Details

### Parameterised SQL and UID sanitisation

The two classic web-app issues — SQL injection and path traversal — are addressed by construction. Every SQL statement in `src/archive/store.rs` uses positional bind parameters; no statement builds a `WHERE` clause from formatted user input. UIDs that become file or directory names are passed through a sanitiser that strips them to the DICOM-permitted character set (digits, `.`, etc.) before being joined onto the archive root. This is the right way to do it, and the analysis flags it as a positive finding rather than just an absent risk.

### Overwrite semantics deserve a second look

`INSERT OR REPLACE` on the instances table and truncating writes on `.dcm` files mean that an attacker (or a misbehaving SCU) that re-stores a SOP UID can overwrite an existing object with no record kept. For most deployments this is the expected behaviour — the SOP UID is supposed to be unique — but in the presence of an attacker who can author DICOM objects (because `[auth]` is off or because `S18` was achieved), it becomes a way to mutate the archive after the fact, undetectably. `R5` and `T1` in the dictionary.

A small mitigation: log overwrites at warning level with the previous and new ingress timestamps and source AE; an installation that observes any overwrite at all in normal operation has an easy detection signal.

### Filesystem mode is umask-dependent

The archive directory is created with `std::fs::create_dir_all`, which respects the process umask but does not explicitly set a mode. On a default Linux umask (`022`), the resulting directory and the files inside it are world-readable. On Windows under LocalSystem, the parent directory's ACL determines the result; LocalSystem-owned files placed in user-writable directories may be readable by any local user depending on inherited ACLs.

For `I1`, `I2`, and `I3`, the install procedure should explicitly set restrictive permissions on the archive root and require the gateway process user to own it. See [§7](07_findings_platform.md) for the deployment-side concerns.

### No encryption-at-rest, no integrity tag

The gateway treats the archive as a trusted store. There is no application-level encryption, no per-object MAC, and no signed manifest. Confidentiality at rest is entirely a property of the filesystem. For deployments where the gateway host might be backed up to media that leave the controlled environment, encryption-at-rest is the operator's responsibility — typically via full-disk encryption or filesystem-level encryption — and this should be called out in deployment guidance.

### Subscriptions table holds Bearer-bearing endpoints

As noted in [§5](05_findings_fhir.md), the `fhir_subscriptions` table stores subscription endpoints and operator-supplied headers verbatim. Where those headers carry a `Authorization: Bearer …` value, the SQLite file is the long-lived store of that credential.

---

[← Findings — FHIR](05_findings_fhir.md) | Next: [Findings — Platform →](07_findings_platform.md)
