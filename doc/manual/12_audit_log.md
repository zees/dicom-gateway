# Audit Log

The gateway can keep its own audit trail: a record of who stored, queried, retrieved, changed or deleted which patient's data, and of every security-relevant event (logins, refused connections, configuration changes). The records are IHE ATNA audit messages (DICOM PS3.15 Annex A.5), stored in a database of their own and read on the admin UI's **Audit log** page. It can also receive other systems' audit messages and so be the site's Audit Record Repository; see [Receiving from other systems](#receiving-from-other-systems).

The audit repository is independent of the backend: it works in archive mode and in gateway mode alike. It can be combined with sending every record to a remote Audit Record Repository (ARR); see [Forwarding](#forwarding).

> _**[Screenshot needed]** — Admin UI, Audit log page: the search form, a result list with a C-STORE and a C-FIND, and the green "Chain verified" banner._

---

## Switching it on

In the configuration editor: **Logging → Audit trail**, tick **Keep an audit repository**; the tab also sets the database path and how long records are kept. Or in the file:

```toml
[atna]
audit_source_id    = "GATEWAY01"         # default: name, else the host name
enterprise_site_id = "Example Hospital"

[atna.repository]
# db          = "audit/<instance>.db"    # default, next to the config file
# retain_days = 2190                     # 6 years; 0 keeps everything
# max_message = 65536                    # bytes
```

An empty `[atna.repository]` table is enough. The save restarts the instance, and the first record is the gateway's *Application Start*.

| Key | Default | Meaning |
|---|---|---|
| `audit_source_id` | `name`, else the host name | `AuditSourceID` of every record: which system wrote it. Set it when several gateways send to one ARR |
| `enterprise_site_id` | — | `AuditEnterpriseSiteID`, usually the hospital or site |

The repository keys are in the [Configuration Reference](03_configuration_reference.md#atnarepository--audit-repository).

An instance configured to keep an audit trail does not run without it: if the database cannot be opened, the instance does not start, and the log says why.

---

## What is recorded

One record per event, not per instance. A C-STORE association that sends 2000 images of one study gives one *Instances Transferred* record listing the SOP classes and counts.

| Event | When |
|---|---|
| Application Activity | The gateway starts and stops |
| Instances Transferred | C-STORE and STOW-RS (create); C-GET, C-MOVE, WADO-RS and SEND-RS (read) |
| Begin Transferring | When a retrieve starts sending a study |
| Query | C-FIND, QIDO-RS, FHIR Patient and ImagingStudy searches, archive browser searches; the query itself is part of the record |
| Instances Accessed | Deletes, patient corrections, instances changed or created by a pipeline, instances opened in the archive browser |
| Patient Record | Edits, merges and moves on the [Patients](10_patients.md) page; old and new patient |
| User Authentication | Admin UI login, failed login and logout |
| Security Alert | A refused TLS handshake or certificate; a refused token, AE title or caller (at most one per kind and peer per minute); configuration saves; client onboarding, trusted certificates and the token API; audit records lost; a broken hash chain |
| Audit Log Used | Every search and every record opened on the Audit log page; every retention run |

**In gateway mode** a relayed operation gives two records: one for the client → gateway leg and one for the gateway → backend leg, with the client as the requestor of both. A C-MOVE has a third leg, to the move destination. An auditor can then match the gateway's backend-leg record against the PACS's own.

**Who** is taken from what the gateway verified, in this order: the token's subject (or AE title), the client certificate's name, the calling AE title. A calling AE title that nothing authenticated is recorded as an AE title, not as a user.

---

## Reading the log

Follow the **Audit** link on the dashboard, the Patients page or the Clients page, or go to `/audit` on the admin UI. The page needs the admin UI (`[admin] enabled = true`); without it, nothing can read the log, although it is still written.

**Search** filters by time, event, outcome, user or AE title, Patient ID, Study Instance UID, audit source, and *only records that did not parse*. Results are listed newest first, 100 at a time; **Older records** loads the next 100.

Click a record to see its **participants** (who, in which role, from which address, and who asked), its **objects** (patients, studies, queries) and the **message as received**, pretty-printed.

**Reading the log is itself recorded.** Each search and each opened record adds an *Audit Log Used* record naming the reader and what they searched for. An auditor can therefore see who looked at the log and for which patient.

### Who may read it

| `[atna] enforce` | Who reads the log | Recorded as |
|---|---|---|
| off (default) | Whoever may use the admin UI | The account, or `admin UI without login` when the UI has no accounts |
| on | Only a logged-in account with `audit_reader = true` | The account |

Mark an account as an audit reader in the file. Accounts are never edited by the browser form:

```toml
[[admin.users]]
name          = "auditor"
password_hash = "$argon2id$..."
audit_reader  = true
```

Under `enforce`, an admin UI without accounts shows the page, but nobody can read the records. The log names patients and who looked at them; without a login nothing would say who read it.

---

## Tamper evidence

Every record carries a SHA-256 hash over the previous record's hash and its own content: its sequence number, when it was received, where it came from and the message bytes. Changing or deleting a record in the middle breaks the chain from that record on.

- **At startup** the newest 1000 records are checked.
- **Verify chain** on the Audit log page checks the whole chain. Verifying is recorded as Audit Log Used.

The result is a banner on the page: green *Chain verified* with the number of records, or red *The audit chain is broken at record N* with the reason. A broken chain is also an `ERROR` in the gateway log and a Security Alert (outcome major failure) in the repository itself, written after the break.

This is **evidence, not protection**. Someone with full access to the host can rewrite the database and compute a new, consistent chain. Only a copy outside the host guards against that: send the records to a remote ARR as well ([Forwarding](#forwarding)).

---

## Retention

`retain_days` (default 2190, six years) is how long a record is kept. Once at startup and then once a day, records received earlier than that are deleted, oldest first. The chain then starts from the last deleted record, so it still verifies. Each retention run that deletes records adds an Audit Log Used record by the gateway, with the number deleted.

`retain_days = 0` keeps everything. Six years is a common regulatory minimum, not an IHE requirement; check what your site has to keep.

Deleting studies, rebuilding the archive index or merging patients never touches the audit repository.

---

## Forwarding

With `[atna.audit]` configured as well, each record is stored locally **and** sent to a remote ARR over syslog (TLS or UDP). The Audit log page shows the state of the forwarding in a banner: the target, messages sent since the start and the backlog, or the error when sending fails. Records wait in a spool on disk while the ARR is unreachable.

A remote ARR is where the authoritative copy belongs: it is outside the host, and in gateway mode it is where the PACS's records are too. The local repository is then a buffer and a quick way to look things up.

`[atna.audit]` is described in the [Configuration Reference](03_configuration_reference.md#atnaaudit--sending-to-an-audit-record-repository).

---

## Receiving from other systems

The repository can also be the site's Audit Record Repository: modalities, viewers and the PACS send their audit messages to it (ITI-20), and they are stored, searched and verified like the gateway's own.

```toml
[atna.repository]
listen_tls       = "0.0.0.0:6514"          # syslog over TLS, RFC 5425
# listen_udp     = "0.0.0.0:514"           # syslog over UDP, RFC 5426
allowed_networks = ["10.20.0.0/16"]        # optional; blank accepts every sender
```

In the configuration editor these are **Receive over TLS**, **Receive over UDP** and **Accept senders from** on the Audit trail tab.

**Over TLS** the gateway presents its `[frontend]` certificate and **requires a client certificate** from every sender, verified against `[frontend] tls_client_ca` (and `tls_crl`). Both are required for `listen_tls`. TLS 1.3 and 1.2 are offered whatever `tls_version_mode` says, because many audit senders speak only 1.2. A sender without a valid certificate is refused at the handshake and recorded as a Security Alert (Node Authentication). The gateway CA's client certificates (the [Clients](09_clients.md) page) are accepted as well when the client CA includes it: a certificate issued to a modality also lets it send audit messages.

**Over UDP** nothing is encrypted and nothing authenticates the sender; anyone who can reach the port can store a record. `[atna] enforce` refuses `listen_udp`. Use it only for devices that cannot do TLS, and restrict it with `allowed_networks`.

**`allowed_networks`** is checked before the TLS handshake and on every datagram. A refused sender is counted and recorded as a Security Alert (Use of Restricted Function), at most once a minute per address.

**What is stored.** Every message, as received, whatever it is: a DICOM audit message, a message in the older RFC 3881 format, or syslog that is not an audit message at all. One that cannot be read is stored with the reason and shows up under *only records that did not parse*. The record says **where it came from**: the sender's address and, over TLS, its certificate's subject. That, not the AuditSourceID inside the message, is what tells you who sent it: a message can claim any source.

A message longer than `max_message` is stored truncated and flagged; the rest of it is read and discarded. A TLS sender that breaks the framing (anything but `length SP message`) has what it sent stored, is disconnected, and is recorded as a Security Alert.

**When the repository is busy.** A TLS sender waits: the gateway stops reading until it has stored what it has, so TCP slows the sender down and nothing is lost. A UDP message that arrives while the queue is full is dropped, counted per sender, and the loss is recorded as Audit Recording Stopped.

**Forwarding.** With `[atna.audit]` as well, every received message is also sent on to that ARR, byte for byte. A message that came from that ARR is not sent back to it. A configuration whose `[atna.audit]` points at this instance's own listener is refused. Two gateways that forward to each other are not detected: do not set that up.

**The Audit page** shows a **Receiving** panel: the listeners, and per sender the certificate, records in the last hour, the total since the start, how many did not parse, how many were dropped, and the last message. Click a sender to search what it sent; the search's **Sent from** field takes `local` (the gateway's own records) or a sender's address.

## Where the data is, and who can read it

The database is `audit/<instance>.db` next to the configuration file, with SQLite's `-wal` and `-shm` files beside it. On Linux the `audit` folder is created readable by the service account only (`0700`); on Windows it inherits the configuration folder's permissions.

The database holds **patient data**: patient IDs and names, study UIDs and the content of queries. Protect it and its backups like the archive itself.

A message longer than `max_message` bytes is stored truncated and flagged; it usually no longer parses and shows up under *only records that did not parse*.

The records are full DICOM audit messages: any tool that reads ATNA messages can read the `raw` column.

---

## What it is not (yet)

- **No search over FHIR.** Retrieving records with ITI-81, and receiving them as FHIR AuditEvents, is planned (plan 44 part C). Records are read on the Audit page only.
- **No disk quota.** Records are kept for `retain_days`, however many there are. A sender that floods the receiver fills the disk; watch the Receiving panel.
- **No export.** A search result cannot yet be downloaded as CSV or as a set of messages.
- **No alerting.** Nothing raises an alarm on repeated failed logins or refused connections; the records are there to be searched.
