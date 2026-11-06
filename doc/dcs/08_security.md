# 8 Security

## 8.1 Introduction

The DICOM Gateway supports encrypted transport for all network interfaces using TLS. Both DICOM-TLS (PS3.15) for the DIMSE SCP/SCU and HTTPS for the DICOMWeb HTTP server and client are supported. Client authentication is available as certificate-based mutual TLS (mTLS) on both frontend listeners (`frontend.tls_client_auth_*`, see 8.4.2), and — when the backend is the local archive — as JWT Bearer token authentication via the `[auth]` configuration section, covering both the DICOMWeb HTTP frontend and the DIMSE SCP frontend. In gateway mode (DICOMWeb or DIMSE SCU backend) the gateway does not authenticate clients itself; a presented token is relayed to the backend target, which is the authority on access. See 8.8.

## 8.2 External Network Requirements

- The gateway and its peers must be reachable over TCP/IP.
- For DICOM-TLS, the gateway's certificate must be trusted by the connecting SCU, and vice versa for mTLS.
- For HTTPS, standard PKI trust chains apply. A custom CA certificate can be provided when using self-signed certificates.
- Time synchronization: the gateway uses the operating system clock and neither sets nor checks it. Where audit messages are sent (8.9), the host must run an NTP client synchronized to the site's time source with an accuracy better than one second (IHE Consistent Time). The gateway is not itself a Time Client actor.

## 8.3 TCP Port Configuration

| Interface | Default Port | Configurable |
|-----------|-------------|--------------|
| DIMSE SCP (TCP) | 11112 | Yes (`frontend.scp.port`) |
| DICOMWeb HTTP(S) | 8080 | Yes (`frontend.dicomweb.bind_addr`) |
| DIMSE SCU backend | configurable | Yes (`dimse_client.port`) |
| DICOMWeb backend | derived from `base_url` | Yes (`dicomweb.base_url`) |
| Audit messages received, syslog TLS | none (off); 6514 customary | Yes (`atna.repository.listen_tls`) |
| Audit messages received, syslog UDP | none (off); 514 customary | Yes (`atna.repository.listen_udp`) |
| Audit messages sent | 6514 (TLS), 514 (UDP) | Yes (`atna.audit.port`) |

## 8.4 DICOM Security Profiles Support

### 8.4.1 Secure Use and User Identity Profiles

User Identity Negotiation (PS3.7 Annex D.3.3.7) is supported on both inbound and outbound DIMSE associations. Inbound handling depends on the configured backend:

- **Local archive backend with `[auth]` present:** the gateway requires `IdentityType = 5 (JWT)` in the User Identity sub-item and validates it against the registered client list; associations presenting no User Identity item, an unsupported identity type, or an unrecognized token are rejected with A-ASSOCIATE-RJ (Service User, No Reason Given).
- **Identity binding** (`[auth] bind_identity`, default on): the Calling AE Title must equal the AE title the token was issued for. Otherwise the association is rejected with A-ASSOCIATE-RJ (Service User, Calling AE Title Not Recognized). When DICOM-TLS carries a client certificate, its subject CN must equal that AE title as well; otherwise the accepted association is aborted (A-ABORT). A token that carries an expiry (`exp`) is also verified against the signing key and refused once expired.
- **Local archive backend without `[auth]`:** inbound User Identity sub-items are silently ignored and all associations are accepted.
- **Gateway mode (DICOMWeb or DIMSE SCU backend):** the gateway performs no validation. Associations are accepted whether or not a User Identity sub-item is present, and a presented JWT is relayed to the backend (see 8.5.1). The `[auth]` section is not consulted in this mode.

On outbound associations to a DIMSE backend, the gateway forwards the JWT received on the inbound interface as a User Identity sub-item (type 5) in the A-ASSOCIATE-RQ. Associations carry no User Identity sub-item when the client presented no token.

### 8.4.2 Secure Transport Connection Profiles

The gateway supports the following PS3.15 Annex B profiles:

| Profile | Support |
|---------|---------|
| Basic TLS Secure Transport Connection Profile | Yes |
| TLS 1.3 Secure Transport Connection Profile | Yes (default) |
| AES TLS Secure Transport Connection Profile | Yes (via TLS 1.2 cipher negotiation) |

**TLS implementation:** `rustls` library (memory-safe Rust, no OpenSSL).

**Protocol versions supported (frontend, configurable via `frontend.tls_version_mode`):**

| Config value | Protocols offered |
|-------------|-------------------|
| `tls_1_3` (default) | TLS 1.3 only |
| `tls_1_3_with_fallback_1_2` | TLS 1.3, TLS 1.2 |
| `tls_1_2` | TLS 1.2 only |

**Protocol versions (backend connections):** TLS 1.2 and TLS 1.3 offered; server selects.

**Cipher suites:** Delegated to `rustls` defaults, which offer only ECDHE key exchange with AES-GCM or ChaCha20-Poly1305, the suites recommended by BCP 195. Known-weak suites (RC4, 3DES, NULL cipher, anonymous cipher, CBC) are not offered. In particular `TLS_RSA_WITH_AES_128_CBC_SHA`, the suite older DICOM TLS and IHE ATNA configurations name as their baseline, is **not** offered: a peer that offers only that suite cannot connect. The cipher suite list cannot be manually configured.

**Certificate:** A shared PEM certificate chain and private key file are used for both the DIMSE SCP and the DICOMWeb HTTPS server (`frontend.tls_cert`, `frontend.tls_key`). Independent enable/disable flags (`frontend.tls_dimse_enabled`, `frontend.tls_dicomweb_enabled`) allow fine-grained control.

**Client certificate authentication (mTLS):**
- Inbound (DIMSE SCP and DICOMWeb HTTPS): configurable per listener via `frontend.tls_client_auth_dimse` / `frontend.tls_client_auth_dicomweb`. Client certificates are verified against the CA bundle in `frontend.tls_client_ca` (shared by both listeners, like the server cert/key):

  | Mode | Behavior |
  |------|----------|
  | `off` (default) | No CertificateRequest is sent; clients are not authenticated by certificate. |
  | `optional` | A certificate is requested and verified when presented; connections without one are still accepted. Intended for migration windows. |
  | `required` | The TLS handshake is rejected unless the client presents a certificate that verifies against `tls_client_ca`. |

  Verification is transport-level: a rejected certificate terminates the handshake before any DIMSE association or HTTP request is processed. The verified certificate identity is not currently mapped to `allowed_callers` or `[auth]` identities. Configuration fails closed: enabling a client-auth mode without `tls_client_ca`, without server cert/key material, or with the listener's TLS disabled is a startup error — it never degrades to an unauthenticated listener.
- Outbound (SCU, DICOMWeb client and remote-FHIR client): client certificate and key can be configured per connection (`tls_client_cert`, `tls_client_key`).

### 8.4.3 Media Storage Security Profiles

Not implemented.

### 8.4.4 Attribute Confidentiality Profiles

Not implemented. The gateway does not de-identify datasets.

### 8.4.5 Digital Signature Profiles

Not implemented.

### 8.4.6 Additional DICOM Security Profiles

Not implemented.

## 8.5 User Identity Negotiation Support

### 8.5.1 Association Initiation

When the backend is a DIMSE SCP and the client presented a token on the inbound interface, the gateway includes a User Identity sub-item (`IdentityType = 5, JWT`) in the outbound A-ASSOCIATE-RQ. The JWT is the same token that was received inbound — either via `Authorization: Bearer` header (DICOMWeb frontend) or via an inbound DIMSE User Identity sub-item — forwarded byte-for-byte. Forwarding is unconditional: it does not require the `[auth]` section, and the token is not validated by the gateway first.

When the client presented no token and `dimse_client.auth_token` is configured, that configured JWT is sent instead. A client-presented token always takes precedence over the configured one. No User Identity sub-item is sent when the client presented no token and none is configured, or when the backend is not DIMSE.

### 8.5.2 Association Acceptance

Archive backend with `[auth]` configured: User Identity sub-items are required and validated. The JWT in the primary field is hashed (SHA-256) and compared against the registered client list. Invalid or absent tokens result in association rejection. Archive backend without `[auth]`, or any gateway-mode backend: User Identity sub-items are accepted without validation and never cause rejection.

## 8.6 Web Services Security Features

- HTTPS is supported on the DICOMWeb HTTP frontend (TLS 1.2/1.3, with optional client-certificate authentication against `frontend.tls_client_ca` — see 8.4.2).
- HTTPS is supported on the DICOMWeb HTTP backend client (TLS 1.2/1.3, with optional custom CA and mTLS client certificate).
- HTTP Bearer token authentication is supported and enforced when the backend is the local archive and `[auth]` is configured. All DICOMWeb endpoints then require an `Authorization: Bearer <token>` header; requests without a valid token receive `401 Unauthorized`. The `/health` endpoint (top-level, outside the DICOMWeb mount path) is always exempt and suitable for load-balancer health checks. When `[auth]` is absent, all requests are accepted without authentication.
- In gateway mode no request is rejected for authentication reasons: a presented Bearer token is relayed to the backend target unvalidated, and requests without one are forwarded with no credential attached. Restricting access to the gateway itself in this mode is done at transport level (mTLS, see 8.4.2) or by network controls.
- CORS headers are not emitted. Cross-origin browser access requires a reverse proxy.

## 8.7 Other Security Features

### 8.7.1 Media Storage Security

Not applicable (media services not implemented).

### 8.7.2 Network Security

- Optional AE title and source IP allowlisting is available in archive mode (`archive.accept_any_aet = false`, `archive.allowed_callers`). Associations from non-allowlisted callers are terminated with A-ABORT after the UL association is established. When JWT authentication is enabled via `[auth]` (archive mode only), a valid JWT is required regardless of source IP or AE title; the `allowed_callers` allowlist is no longer the primary access control gate.
- No firewall rules are configured by the gateway; port access control is the responsibility of the operating system and network infrastructure.

### 8.7.3 Other Security Features

The gateway logs all inbound associations, DIMSE commands, and HTTP requests with peer address and relevant UIDs at configurable log levels. This operational log is not an audit trail; the audit trail is described in 8.9.

## 8.8 JWT Client Authentication

What the gateway does with a client-presented JWT depends on the configured backend:

**Local archive backend — access control.** The gateway owns the data and is the access authority. When `[auth]` is present, both the DIMSE SCP and DICOMWeb HTTP frontends enforce token-based authentication against the registered client list. Tokens are not forwarded, as there is no remote backend.

**DICOMWeb or DIMSE SCU backend (gateway mode) — transparent relay.** The gateway does not own the data and performs no validation of its own. A presented token is forwarded byte-for-byte to the backend target, which applies its own authorization rules. The `[auth]` section is not consulted and has no effect in this mode.

The remainder of this section describes archive-mode token issuance and validation, followed by the relay behaviour that applies in gateway mode.

**Token issuance:** Tokens are HMAC-SHA256 signed JWTs (RFC 7519) issued in the gateway's browser admin UI (Configuration → Frontend → Authentication). Claims: `sub` (registered AE title label), `iat` (issue timestamp). No expiry (`exp`) is set; tokens are valid indefinitely until manually revoked.

**Token storage:** Only `hex(SHA-256(token_string))` is persisted in the TOML config file. The plaintext token is displayed once at generation time and cannot be recovered. A lost token must be regenerated, which invalidates the previous one.

**Validation (archive mode only):** The presented token string is hashed (SHA-256) and compared against stored hashes. JWT signature is not re-verified at validation time; the signing key is used only at issuance.

**Inbound delivery paths (client → gateway):**

| Interface | Mechanism |
|-----------|-----------|
| DICOMWeb HTTP | `Authorization: Bearer <token>` request header |
| DIMSE SCP | PS3.7 Annex D.3.3.7 User Identity Negotiation, `IdentityType = 5 (JWT)`, token UTF-8 encoded in the primary field |

**Token forwarding (gateway → backend):**

The gateway transparently forwards a client-presented token to the backend using the native protocol of that backend:

| Inbound | Backend | Forwarding mechanism |
|---------|---------|----------------------|
| DICOMWeb HTTP Bearer | DIMSE SCP | A-ASSOCIATE-RQ User Identity sub-item, `IdentityType = 5 (JWT)` |
| DIMSE User Identity (JWT) | DICOMWeb HTTP | `Authorization: Bearer <token>` request header |
| Either | Local archive | No forwarding (local store, no remote auth) |

Forwarding is unconditional: it does not require the `[auth]` section, and the forwarded token is not validated by the gateway beforehand. The gateway's own client list grants nothing downstream — the backend must independently recognize the forwarded token, or the request fails at the backend.

**Configured fallback token.** A token may be configured on the backend connection (`dicomweb.auth_token`, `dimse_client.auth_token`) for clients that cannot authenticate themselves — typically a DIMSE SCU with no User Identity Negotiation support reaching a backend that requires a credential. It is presented only when the client supplied none; a client-presented token always takes precedence, so a client that authenticates for itself keeps its own identity toward the backend. Where neither exists, the request is forwarded with no credential attached. The configured token is opaque to the gateway, issued by whatever service the backend trusts, and is also presented on the `echo` health probe so that an authenticated backend reports a real result rather than appearing unreachable. It does not apply to C-MOVE destinations or SEND-RS destination URLs, which are separate peers. The fallback token may change at runtime: with `[admin] allow_token_api` it can be replaced through the admin listener without a restart, and the next request presents the new value. The replacement is held in memory only; after a restart the configured value applies again.

**Limitations (test implementation):**

- In gateway mode the gateway does not authenticate clients at all; access control depends entirely on the backend target and on transport-level controls (mTLS, network filtering).
- Tokens do not expire.
- No token blocklist; revocation requires editing the config file and restarting.
- The HMAC signing key, and any configured backend `auth_token`, are stored in the TOML config file in plaintext.
- JWT signature is not re-verified on each request.
- Calling AE title is not matched against the token's `sub` claim.

## 8.9 Audit Trail

The gateway is an IHE ATNA **Secure Application**: it audits its own actions, not those of the operating system it runs on (logins to the host, OS configuration, file access by other programs). It is not a Secure Node. The integration statement is in section 10; the syslog transport is configured as in 6.6.

### 8.9.1 Audited events

Audit messages follow PS3.15 Annex A.5. One message is produced per study per association or HTTP request, not per instance, listing the SOP classes and instance counts of the study.

| Event (EventID) | EventTypeCode / action | Emitted for |
|---|---|---|
| Application Activity (110100) | Application Start (110120), Application Stop (110121) | Start and orderly stop of the gateway process |
| DICOM Instances Transferred (110104) | Action C | C-STORE and STOW-RS |
| DICOM Instances Transferred (110104) | Action R | C-GET, C-MOVE, SEND-RS, WADO-RS retrieve and metadata, frames and bulk data |
| Begin Transferring DICOM Instances (110102) | — | The leg on which the gateway sends a retrieved study, once it starts sending |
| Query (110112) | — | C-FIND; QIDO-RS and FHIR Patient / ImagingStudy searches (recorded under the Study Root C-FIND SOP Class, with the request path and query string as the query) |
| DICOM Instances Accessed (110103) | Action D | DICOMweb DELETE, deletes in the archive browser |
| DICOM Instances Accessed (110103) | Action U | Patient corrections; instances changed by a pipeline script |
| DICOM Instances Accessed (110103) | Action C, R | Instances created by a pipeline script; instances viewed in the archive browser |
| Patient Record (110110) | Action U | Patient edit, merge and move in the admin UI (old and new patient) |
| User Authentication (110114) | Login (110122), Logout (110123) | Admin UI login (success and failure) and logout |
| Security Alert (110113) | Node Authentication (110126) | A refused TLS handshake on a frontend listener; a client certificate that does not match the token's identity |
| Security Alert (110113) | Use of Restricted Function (110132) | A refused token, AE title, `allowed_callers` entry, or DICOMweb `401`; a C-MOVE to `RET<port>` refused under strict mode; a broken audit hash chain. Rate-limited to one message per kind and peer per minute |
| Security Alert (110113) | Software Configuration (110131) | A configuration save in the admin UI |
| Security Alert (110113) | Security Configuration (110129) | Client onboarding, trusted backend certificates, the runtime token API |
| Security Alert (110113) | Audit Recording Stopped (110133) | Audit messages lost because the queue or the spool was full |
| Audit Log Used (110101) | — | Searches and record views on the admin UI's Audit page; retention runs of the local repository |

**Gateway mode.** With a DICOMweb or DIMSE backend, a relayed operation produces one message for the client → gateway leg and one for the gateway → backend leg, with the client as the requestor in both. A C-MOVE has a third leg, gateway → move destination. When the backend leg uses the configured fallback token rather than the client's own, the gateway is listed as the participant presenting the credential.

**Participant identity.** The requesting ActiveParticipant's UserID is, in order of preference: the token's subject (or AE title), the client certificate's subject, the calling AE title. NetworkAccessPointID is the peer's IP address. A calling AE title that was not authenticated is recorded as an AE title (AlternativeUserID), not as a user.

**Patient and study objects.** Studies are identified by Study Instance UID (ParticipantObjectIDTypeCode 110180), with the SOP classes, counts and accession number in the description; patients by Patient ID (type code 2), as `ID^^^&issuer&ISO` when the issuer is known. Queries carry the C-FIND identifier, or the QIDO-RS / FHIR query string, base64-encoded in ParticipantObjectQuery.

**Not audited.** Association limits and rate limiting (capacity, not a security decision); a connection that closes without an authentication attempt; FHIR Subscription create, update and delete; operating-system events.

### 8.9.2 Node authentication (strict mode)

`[atna] enforce = true` (default `false`) makes the gateway refuse to start with any connection carrying patient data that is not mutually authenticated TLS:

- the DIMSE and DICOMweb listeners need TLS with `tls_client_auth_* = "required"`;
- a non-loopback admin listener needs TLS and `require_client_cert`; the archive browser must be bound to loopback;
- the backend, every move destination, a remote FHIR endpoint and the Audit Record Repository need TLS with a client certificate; an OAuth token endpoint must be HTTPS;
- syslog over UDP is refused, for sending (`atna.audit.transport`) and for receiving (`atna.repository.listen_udp`).

The syslog TLS receiver always requires a client certificate, with or without strict mode.

A C-MOVE to an auto-routed `RET<port>` destination, which connects back without TLS, is refused at runtime with status A801 and a Security Alert.

Without `enforce`, TLS settings are not checked as a whole, and audit messages can be produced on their own.

### 8.9.3 Limitations

- The gateway does not require `[atna.audit]` under `enforce`; a strict configuration may send its audit messages nowhere, or keep them only locally.
- Audit messages lost when the spool is full are counted and reported, not kept. There is no "fail closed" mode that stops traffic while the Audit Record Repository is unreachable.
- Messages larger than 65 507 bytes cannot be sent over UDP; they are logged and dropped.
- A reverse proxy terminating TLS on the gateway's host is not supported under `enforce`, and connection failures it handles are not audited by the gateway.
- The event set and codes were written from PS3.15 Annex A.5 and IHE ITI TF-2 as known when the feature was built; they have not yet been validated against the current releases or the Gazelle audit message validator.
