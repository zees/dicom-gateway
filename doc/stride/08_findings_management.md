# Findings — Management Surfaces

Three listeners sit beside the DICOM data path. None of them existed when this analysis was first written:

- The **admin UI** (`src/admin/`) — a browser UI for live transfers, performance, SOP classes and FHIR subscriptions, plus a configuration editor that can trust certificates and restart the service, and a Clients page that runs the instance's CA and issues client tokens and certificates.
- The **observe endpoint** (`src/observe/`) — a Unix socket or Windows named pipe that streams the gateway's state to the tray application and to `dicom-gateway attach`.
- The **archive browser** (`src/archive_browser/`) — a test feature: a study tree over the local archive that can dump, delete and send data.

Each runs on its own address, apart from the DICOMweb router. That separation is deliberate: the data listener's credentials give AE-scoped access to data, not control of the gateway, and nesting the operator UI in it would put both behind one credential. Each of these listeners also fails soft — if it cannot bind, the gateway logs the failure and keeps serving DICOM.

## STRIDE Profile

| STRIDE | Dictionary refs | Manifestation in the gateway |
|---|---|---|
| Spoofing | `S2`, `S4`, `S15`, `S17` | Admin UI: argon2id password login with a per-address lockout, optional client certificate. Without accounts it has no login and relies on a loopback binding. On a loopback admin UI without TLS, nothing checks the `Host` header, so a DNS-rebinding page can reach it. Archive browser: no login at all, loopback by default, with a `Host` check. Observe: OS account only. |
| Tampering | `T2`, `T7`, `T12`, `T16` | Admin UI can rewrite `config.toml` (switch off `[auth]`, repoint backends, add clients), write a backend's certificate as a trusted CA, and issue client certificates from the gateway CA the frontend trusts. Archive browser can delete from the archive when `allow_delete` is on. With `allow_token_api` on, the backend token API replaces the backend's fallback credential with no login. The Patients page rewrites patient identity in stored files when `allow_patient_edit` is on (recorded in the files and the journal, undoable). |
| Repudiation | `R4`, `R7` | Logins, failed logins, lockouts, configuration saves, certificate trust, and every client issue, revocation and removal (with AE title and serial) are logged with the user name. Archive-browser actions have no user to record. With `[atna.repository]`, these are also audit records, hash-chained, and reading them is itself recorded. |
| Information Disclosure | `I1`, `I4`, `I5`, `I11` | The admin UI and observe endpoint show AE titles, peer addresses, UIDs, request routes and timings. A client bundle carries a private key and a bearer token. The gateway CA key sits beside the configuration. The archive browser shows full study trees and can dump objects — full PHI. It can also send them to any address typed into the page. The Audit page shows patient IDs, names and query contents from the audit repository. |
| Denial of Service | `D1`, `D3` | The admin UI can restart the service. A misconfiguration in `[admin]` refuses only the admin listener. |
| Elevation of Privilege | `E10`, `E11`, `E16` | A session on the admin UI is effectively operator access to the gateway. The archive browser's send turns anyone who can reach it into a SEND-RS caller without a token. |

## Details

### Admin UI: listener rules

`[admin]` is off by default. When on, it binds `127.0.0.1:8443` unless `bind_addr` says otherwise. `AdminConfig::listen_refusal` (`src/config.rs`) enforces the rules for a non-loopback address:

- **TLS is required**, from the admin listener's own `tls_cert` / `tls_key`. It never borrows the frontend certificate, so rotating one does not affect the other. `allow_network_without_tls` waives this for closed test networks.
- **At least one account is required** (`[[admin.users]]` with a `password_hash`). `allow_network_without_login` waives this.
- **A client certificate can be demanded** on top of the login (`require_client_cert`, verified against `[admin] tls_client_ca`). It never falls back to the gateway CA or the bundle holding it, so a certificate issued to a modality does not open the admin UI; the listener refuses to start rather than trust them.

Both waivers are logged as warnings at startup, and so is a loopback UI without accounts. Those rules make the dangerous configurations explicit rather than accidental, which is the right shape.

### Admin UI: login and sessions

- Passwords are argon2id hashes made by `dicom-gateway admin passwd`. A failed login for an unknown user still costs one argon2 verification, so response timing does not reveal which accounts exist.
- Five failures from one address within fifteen minutes lock that address out for five minutes (`S17`). The lockout is per address, so an attacker with many addresses is slowed but not stopped. Long random passwords are the real defence.
- Session cookies are `HttpOnly; SameSite=Strict`, and `Secure` when the listener speaks TLS. Sessions expire after `session_ttl_minutes` (60 by default).
- Every state-changing request needs a CSRF token: in a header for `fetch` calls, in a hidden field for the configuration form. Both are compared in constant time.

### Admin UI without login is open to DNS rebinding

With no accounts, the UI serves everyone who reaches it, and the CSRF check uses a per-process token (`open_csrf`) that the index page embeds. That is safe only if no one but the local user can load the page. The loopback binding is meant to ensure that, but on its own it is not enough:

1. The operator, on the gateway host, opens a malicious web page.
2. The page's host name is rebound to `127.0.0.1`, so its scripts can now make same-origin requests to `http://<attacker-name>:8443/`.
3. The script loads `/`, reads the embedded CSRF token, and posts to `/config` or `/api/...`.

That can rewrite the configuration — switch off `[auth]`, repoint a backend, add a client token — and restart the gateway (`T2`, `S4`, `E11`). Even with only `GET`, the page can read the snapshot and HTTP-request APIs (`I4`).

The archive browser closes exactly this hole: while it is bound to loopback, it answers only requests whose `Host` is a loopback name. The admin UI has no such check (`src/admin/server.rs`). TLS on the admin listener defeats the attack, because the attacker's name does not match the certificate, but TLS is not required on loopback. Configured accounts defeat it too, because the rebinding page has no session. The exposed case is therefore a loopback admin UI with **no accounts and no TLS** — which is the minimal configuration. The fix is the same `Host` allow-list the archive browser uses. See [§9](09_recommendations.md), item 17.

### Admin UI: what a session can do

A logged-in operator can:

- Edit every section of `config.toml` except `[admin]` and `[observe]`, and save it (`allow_config_write`, default on). On Linux the file watcher restarts the gateway on save.
- Onboard, re-issue, revoke and remove clients on the Clients page: tokens, certificates from the gateway CA, move destinations and allowed callers. The UI mints `secret_key` and creates the CA when it first needs them. See the next section.
- Restart the service (`allow_restart`, default on).
- Run connection tests against backends, and, when a TLS handshake fails for want of a CA, write the backend's certificate chain as a trusted CA file. The operator must confirm the certificate's SHA-256 fingerprint as shown. This is trust-on-first-use: it is as good as the network path at that moment and as careful as the operator is in comparing the fingerprint (`S2`, `T16`).
- Delete FHIR subscriptions, reset performance data, and forget learned SOP classes.

In effect a session is operator access. The two `allow_*` switches are the way to make the UI read-only where that is enough. The connection test makes the gateway open connections to addresses entered in the form. That is an SSRF primitive, but only for someone who can already rewrite the configuration.

### Admin UI: the backend token API

Plan 40 (arc42 ADR-25) adds `GET`/`PUT`/`DELETE /api/backend/auth-token` to the admin listener. It replaces a relaying backend's fallback `auth_token` in memory, so a rotator script can keep a short-lived token current without a restart. It is a **write endpoint without authentication**: it takes no session and no CSRF header (`is_machine_api` in `src/admin/server.rs`). What protects it:

- **Off by default.** It is served only with `[admin] allow_token_api = true`; otherwise its routes answer `404`.
- **The listener's own controls.** It inherits the loopback default `bind_addr`, TLS and `require_client_cert`, which work at the socket and TLS layers. A non-loopback admin UI still needs TLS and, unless waived, accounts — but the accounts do not protect this one endpoint.
- **No cross-origin browser access.** `PUT` and `DELETE` with a JSON body are not CORS-simple requests, and the listener answers no preflight, so a web page in the operator's browser cannot send them. `GET` returns no secret.
- **The token is never echoed.** Answers, log lines and the live feed carry only a 12-character SHA-256 fingerprint. Each change is logged with the caller's address (`R4`).

Residual risks:

- **Any local process** that can open a socket to the listener can replace the token (`T2`). It can point the gateway's anonymous traffic at another identity on the backend, or break it with an invalid token (`D1`). It cannot read the current token.
- **DNS rebinding** (previous section) applies here too, and with accounts configured it is no longer stopped by the missing session: the endpoint needs none. TLS on the admin listener still stops it. Item 17's `Host` allow-list would close it.
- **The retrieve cache** treats every fallback token as the same identity, so a token swapped for one of *another* backend identity serves cached data retrieved under the old one until the entries expire (`I1`). Only an operator with access to the endpoint can cause this.

See [§9](09_recommendations.md), item 23.

### Admin UI: the Clients page and the gateway CA

The Clients page (plan 31, arc42 ADR-21) makes the admin UI a certificate authority for the frontend:

- **The CA key** is `pki/<instance>/ca.key` beside the configuration, written `0600` on unix and never overwritten. On Windows it inherits the folder's ACL. Whoever can read it — the service account, a backup, anyone with the configuration folder — can mint client certificates the frontend accepts (`S2`, `I5`). It is exactly as exposed as `[auth] secret_key` already was, which mints tokens. An HSM or out-of-band key is not supported (see [§9](09_recommendations.md), item 22).
- **The bundle** holds the client's private key and bearer token. It is issued only when the admin UI speaks HTTPS or listens on loopback; otherwise the issuing buttons are disabled. It is embedded in the one response page (`Cache-Control: no-store`), never written to disk and never logged. The PKCS#12 password is shown on the same page, so the page as a whole is the secret: anyone who sees it, or a proxy that records it, has the client's identity (`I5`).
- **Transaction:** the draft is checked and saved before the bundle is sent. A failed save undoes the PKI files it wrote, so no key or token exists that the configuration does not refer to.
- **Revocation** is a CRL loaded at startup, so a revoked certificate stops working at the restart that every save causes. There is no OCSP; clients never fetch the CRL.
- **Identity binding** (`[auth] bind_identity`, default on) ties a token to its AE title and to the certificate issued with it. A certificate or token lifted from one client cannot be used under another client's name (`S2`, `S8`).
- **A CSR** is signed with its public key only; its subject and extensions are ignored, so a client cannot ask for a CA certificate, a server certificate or another AE title (`E10`).

### Admin UI: the audit repository

Plan 44 (arc42 ADR-27) adds an audit repository, `[atna.repository]`: a SQLite database of the gateway's ATNA audit records, read on the admin UI's Audit page.

- **PHI at rest.** The database (`audit/<instance>.db` beside the configuration, with its `-wal` file) holds patient IDs and names, study UIDs, and the full content of C-FIND, QIDO-RS and FHIR queries. On unix its folder is created `0700`; on Windows it inherits the configuration folder's ACL. Backups carry the same data (`I1`, `I5`). It needs the same protection as the archive, and it outlives the archive's data: deleting a study leaves its audit records, by design, for `retain_days` (six years by default).
- **A new privilege.** `audit_reader` on `[[admin.users]]` gates reading under `[atna] enforce`. Without `enforce`, any admin session reads the log, and on an admin UI without accounts anyone who reaches it does (`I4`). The DNS-rebinding case above therefore exposes the audit log too, on a loopback UI with no accounts and no TLS. Reading is recorded as Audit Log Used, naming the account or `admin UI without login`, so access is at least visible (`R4`). Under `enforce` without any accounts, nobody can read it.
- **Tamper evidence only.** Each record's SHA-256 hash covers the previous one. An edit or deletion in the middle is reported at the next verification (the newest 1000 records at startup, all of them on demand) as an `ERROR` and a Security Alert in the repository. Whoever can write the database file — the service account, an administrator — can delete the tail or rebuild a consistent chain, and nothing local detects it (`T7`, `R7`). Sending the records to a remote ARR (`[atna.audit]`) is the remedy; anchoring the chain head externally is plan 44 open decision 3.
- **Turning it off is an admin action.** Any admin session can switch the repository and the sender off in the configuration editor. The save is recorded as a Software Configuration alert before the restart, so the last record says who did it (`R4`). That is acceptable for a test archive; a production build would restrict it.
- **Availability.** An unopenable database stops the instance from starting: an instance configured to audit does not run without its audit trail (`D1`). A full queue drops events and records the loss as a Security Alert; it never blocks DICOM or HTTP traffic.

**Receiving other systems' records (plan 44 part B).** With `listen_tls` or `listen_udp`, the repository is a network listener of its own:

- **Who may write.** Over TLS, any sender with a certificate from `[frontend] tls_client_ca` (`S2`). That is the same CA the DICOM frontends trust, so a modality's client certificate, including one issued by the gateway CA, also lets it store audit records. A separate client CA for the receiver is not supported. Over UDP, anyone who can reach the port, with a spoofable source address (`S1`, `T7`). `allowed_networks` narrows both; `[atna] enforce` refuses UDP.
- **What a record proves.** The receiver records the sender's address and certificate subject beside each message, and the hash chain covers them. The content is whatever the sender wrote: a sender can claim any AuditSourceID, user or patient. Reviewers must read the origin, not the message, to know who sent it (`R7`).
- **Flooding.** There is no rate limit or quota per sender; records are kept for `retain_days` whatever their volume. A sender with a valid certificate, or anyone on UDP, can fill the disk and bury real records among false ones (`D1`, `D3`). TLS senders are slowed by back-pressure, not refused; at most 256 TLS connections are served at once. The Audit page shows per-sender volume for the last hour.
- **Parsing untrusted input.** Every message goes through the XML parser (`quick-xml`), which is now reachable from the network (`E4`). The page renders every value as text, never as markup.
- **Forwarding.** Received messages are passed on unchanged to `[atna.audit]`, so a remote ARR receives what any accepted sender wrote, under the gateway's certificate.

### Observe endpoint

The tray and `attach` read state over a local endpoint with no network exposure:

- **Unix:** a socket created with mode `0600`, or `0640` when `[observe] observer` names a group. Permissions are set before the endpoint is announced, and a stale socket from a crashed process is removed only if nothing answers on it.
- **Windows:** a named pipe with a protected DACL (`D:P`) granting LocalSystem, Administrators and the owner, plus an optional configured observer. This replaces the default DACL, which would have given Everyone read access to transfer metadata.

The endpoint is read-only and carries metadata, not pixel data. It is protected by OS permissions alone, which is appropriate for a local channel. The protocol is versioned, and a tray from a different build may misread it — a correctness risk, not a security one.

### Archive browser

The archive browser is a test feature and is documented as such (arc42 ADR-14):

- **No login and no TLS.** The code says so, and logs it at startup.
- **Loopback by default** (`127.0.0.1:8090`). While bound to loopback it answers only requests addressed to a loopback name, which stops a DNS-rebinding page from reading the archive.
- **Delete** follows `[archive] allow_delete` and goes through the same backend path as the DICOMweb DELETE, so the change log records it.
- **Multi-select** (plan 46) lets one send or delete cover up to 1000 entries across several patients, which raises the reach of a single mistaken action. Mitigations: `allow_delete`, a confirmation dialog that lists the entries and their totals, and one audit record per study. The exposure assessment below does not change.
- **Send** takes a free-text target: `AET@host:port` for C-STORE or an `http(s)://` root for STOW-RS. The retrieve → deliver pipeline is the same one C-MOVE and SEND-RS use. There is no destination allow-list and no SSRF check.
- Its traffic is deliberately not recorded in the performance view, so it does not appear alongside the DICOM traffic an operator watches.

On loopback this is acceptable: only local users can reach it, and they can typically read the archive files anyway. **Bound to a non-loopback address it is the most dangerous listener in the product.** Anyone who can reach it can read every patient, delete data if deletion is on, and make the gateway send PHI anywhere it can reach (`I1`, `T1`, `S3`, `E16`). Only the `browser_bind_addr` setting stands between the two cases. A non-loopback address gets a startup warning, but nothing refuses it or requires a waiver, as `[admin]` does. The code comment is explicit that sending needs a login or a restriction to configured destinations before the browser is exposed.

---

[← Findings — Platform](07_findings_platform.md) | Next: [Recommendations →](09_recommendations.md)
