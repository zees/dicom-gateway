# Findings — DICOMWeb HTTP

The DICOMWeb frontend exposes QIDO-RS, WADO-RS (including DICOM JSON metadata, bulk data and frames), STOW-RS (Part-10 and DICOM JSON), SEND-RS, a non-standard DELETE, and — on the archive — a changes feed. It is served by an Axum router (`src/dicomweb/server/`) on `[frontend.dicomweb] bind_addr`, `0.0.0.0:8080` by default. On the backend, `src/dicomweb/client/` is a `reqwest`-based HTTPS client that talks to upstream DICOMWeb servers. The two share the gateway's TLS plumbing in `src/backend/tls.rs` and `src/frontend_tls.rs`.

DICOMWeb's threat profile differs from DIMSE in three structurally important ways: (a) TLS is the default transport in real deployments and `rustls` is the only TLS stack, (b) authentication is by HTTP Bearer header, which is a widely-deployed and well-tooled pattern, and (c) the request surface is an HTTP API with a standard parser stack and a multipart body parser, which brings its own set of considerations. Since plan 28 a fourth difference applies: browsers can call the API directly, when CORS is configured.

## STRIDE Profile

| STRIDE | Dictionary refs | Manifestation in the gateway |
|---|---|---|
| Spoofing | `S2`, `S3`, `S4`, `S10`, `S17` | TLS is opt-in (no TLS = `http://` listener). `tls_client_auth_dicomweb` adds client-certificate authentication; a certificate presented with a token must name the token's AE title (`bind_identity`, `403` otherwise). Bearer tokens are validated only in archive mode with `[auth]`; in relay mode they are forwarded unchecked. `S3`: SEND-RS makes the gateway STOW to a URL chosen by the caller. |
| Tampering | `T3`, `T4`, `T9`, `T11`, `T13`, `T16` | STOW-RS accepts user-supplied DICOM objects as multipart `application/dicom` or DICOM JSON with bulk-data parts, and forwards them to the configured backend. UIDs are passed through `sanitize_uid` before they reach a filesystem path. SQL is parameterised. DELETE removes studies, series or instances from the archive when `[archive] allow_delete` is on. |
| Repudiation | `R3`, `R5`, `R7`, `R8` | Requests are logged and listed in the admin UI (method, route, status, negotiated media types, timings) but no signed access record exists. With `[atna.audit]` or `[atna.repository]`, STOW-RS, QIDO-RS, WADO-RS, SEND-RS and DELETE are ATNA audit records, hash-chained in the local repository and sent to an ARR; without them a DELETE is recorded only in the changes feed and the log. |
| Information Disclosure | `I1`, `I2`, `I4`, `I9`, `I12`, `I17` | Without TLS, QIDO-RS results and WADO-RS payloads are cleartext PHI. SEND-RS can push backend data to any URL the gateway can reach. The changes feed reveals which studies changed and when. Error responses carry short messages, not paths or traces. |
| Denial of Service | `D3`, `D12`, `D13` | Request concurrency is capped globally and per source IP (`max_concurrent_requests`, `max_concurrent_requests_per_client`), shedding excess with `503` + `Retry-After`. There is still no request-size limit and no rate limit. A STOW part is read whole into memory before it is admitted to the memory budget. |
| Elevation of Privilege | `E10`, `E11`, `E16`, `E17` | Every valid archive token has the same rights: a token that can query can also STOW, DELETE (if enabled) and SEND-RS. Tokens issued on the Clients page expire with their certificate and are then also verified against the signing key; tokens from before carry no expiry. `E16`: SEND-RS lends the gateway's network position to the caller. |

## Details

### Authentication is opt-in, and enforced only on the archive

The DICOMWeb middleware (`src/dicomweb/server/auth.rs`) behaves differently by backend:

- **Archive backend, `[auth]` present.** A Bearer token is required, hashed with SHA-256 and looked up in `[auth.clients]`. Missing or unknown tokens get `401`.
- **Archive backend, `[auth]` absent.** Every request is accepted. This is the default.
- **Relay backend (DIMSE or DICOMweb upstream).** The token, if any, is extracted and forwarded byte-for-byte; nothing is rejected. The backend `auth_token` is used when the client sent none.

This is intentional — the gateway is a relay, not an identity provider — but it means the *secure-by-default* property is not satisfied at the frontend. In relay mode, the gateway is exactly as open as its upstream.

Authorisation is all-or-nothing. A registered token carries an AE title but no scopes, so any token holder can read, store, delete and send.

### TLS termination, client certificates and outbound TLS

Inbound TLS uses `rustls` with `[frontend] tls_cert` / `tls_key`; the same material serves the DIMSE-TLS and HTTPS listeners. Client-certificate authentication is available through `tls_client_ca` and `tls_client_auth_dicomweb = "off" | "optional" | "required"`, enforced at the handshake by one `ServerConfig` builder (`src/frontend_tls.rs`). A misconfiguration — a mode other than `off` without a CA, a certificate, or TLS — is refused at startup rather than silently downgraded.

Outbound, `src/backend/tls.rs` builds a `reqwest` client with custom-CA support, an explicit pinning verifier, and optional client certificates. Pinning is per-backend: operators who use it must keep pin material in sync with upstream certificate rotation, or the gateway will fail closed at exactly the wrong moment (`D6`).

The admin UI can fetch a backend's certificate chain when a connection test fails and, on the operator's say-so, write it as the backend's trusted CA. This is trust-on-first-use. It is only as good as the network path at the moment the operator clicks, and it is covered in [§8](08_findings_management.md).

### SEND-RS lets the caller choose where data goes

SEND-RS (`POST …/send-requests/{tx_uid}?destination=<url>`) retrieves the matching studies from the backend and STOWs them to `destination`. The handler checks only that the URL parses and builds a STOW client (`src/dicomweb/server/send/handlers.rs`). Nothing checks what the host resolves to. The service is enabled by default.

From STRIDE this is the same shape as the FHIR subscription SSRF ([§5](05_findings_fhir.md)), with two differences. First, the gateway sends *PHI*, not just a notification, so an attacker who can call SEND-RS can push every study the backend will give them to a server of their choosing (`I1`, `I9`). Second, the destination can be an internal STOW-RS or HTTP service that trusts the gateway host, which then receives attacker-selected objects (`S3`, `T11`, `E16`). The STOW carries the caller's own Bearer token, not a gateway credential, so no secret is handed over.

On an archive with `[auth]`, the caller needs a valid token, and in the reference deployment token holders are trusted. The residual risk there is a leaked token. Without `[auth]`, or in relay mode, SEND-RS is open to anyone who can reach the listener.

Mitigations available today: disable it with `disabled_services = ["send_rs"]` under `[frontend.dicomweb]`. The agreed fix is to keep that switch and add the SSRF check on the destination — see [§9](09_recommendations.md).

### DELETE and the changes feed

The non-standard `DELETE` on study, series and instance URLs is served only by the archive and only with `[archive] allow_delete = true`. Otherwise it answers `405`. When enabled, any valid token — or anyone, without `[auth]` — can remove data irreversibly. There is no soft delete and no undo (`T1`, `R5`, `D10`). Deletions are recorded in the changes feed and the log, which gives a detection signal but not a recovery path.

The changes feed (`GET …/changes`) exists only on the archive and sits behind the same middleware as the other routes. It discloses study UIDs and change times (`I4`), which is no more than QIDO already returns to the same caller.

### STOW-RS upload surface

STOW-RS accepts DICOM objects as multipart parts: Part-10 files, or DICOM JSON with separate bulk-data parts. From STRIDE:

- `T3` / `T11`: the gateway stores or forwards what it receives. If `[auth]` is absent (or the gateway relays to an upstream that accepts anonymous STOW), any reachable client can inject DICOM objects into the downstream archive or PACS. Operators must combine `[auth]` or mTLS with a network ACL. `disabled_services = ["stow"]` removes the route where ingest is not needed.
- `D12` / `D13`: there is no request-size cap. Each part is read into memory whole (`multer` `.bytes()`) before the memory budget sees it, so a single very large part can exhaust memory regardless of the budget. Plan 18 proposes per-part and total limits enforced while streaming; it is not built.
- The DICOM JSON parser is new code on the trust boundary. It turns attacker-supplied JSON into DICOM datasets, including bulk-data references between parts, and has no fuzz target.

### DICOMweb → DICOMweb relay

Since plan 30 a DICOMweb frontend can relay to a DICOMweb backend (ADR-20). The gateway then translates between the Part-10 and JSON encodings, or proxies when both sides use the same one. Considerations:

- `/bulkdata-relay/{rest}` fetches `{base_url}/{rest}` from the backend. The host comes from configuration only, and a path with empty or `..` segments is refused (400), so a caller cannot steer the request to another host (`S3`/`E16` do not apply). The route is registered wherever JSON is offered, and exists on the internet-facing listener if the frontend is internet-facing.
- As on every relayed route, the gateway validates no token (`with_enforce_auth(false)`): the backend decides per request. A backend that accepts anonymous requests is therefore reachable anonymously through the gateway, as before with a DIMSE backend. `[dicomweb] auth_token` is presented for clients without a token, which lends that token's rights to every such client; set it only where anonymous access is intended.
- With `[dicomweb] encoding = "binary"` behind a JSON frontend, retrieved instances are kept as PHI on disk in the retrieve cache, with the same controls as the DIMSE cache ([§3](03_findings_dimse.md)): mode `0700`, wiped at start and stop, bounded size and age, and each entry served only to the token that filled it (`I4`, `I21`).
- A `base_url` that points at the gateway itself would loop until the pools ran dry (`D3`). `validate` refuses a local address on the listener's port under the mount, and anything under `public_url`. A loop through another hostname or a reverse proxy is not detected.

### CORS

Plan 28 added `[frontend.dicomweb] cors_allowed_origins` so that a browser viewer such as OHIF can call the gateway directly. The implementation is conservative:

- Empty by default, which sends no CORS headers at all.
- Only explicitly listed origins are allowed. `*` is rejected, as is any entry that is not a valid origin.
- Credentials (cookies) are not allowed; the page must send an explicit `Authorization` header.
- It applies to the DICOMweb routes only, not to FHIR or the admin UI.

The remaining risk is operator error: an allowed origin can issue every DICOMweb call, including DELETE and SEND-RS, using whatever token its user holds. Any XSS on a listed origin therefore becomes an XSS against the archive (`T12`, `E10`). List only origins you control.

### Error responses

The gateway maps internal errors to structured HTTP responses in `src/error.rs`. Upstream failures map to `502`, `503` or `504` rather than a generic `500`. The body of the response should remain free of filesystem paths, SQL fragments, and dependency stack traces; STRIDE `I12` (Error-handling information disclosure) is not currently triggered by the code paths reviewed but is a recurring class of regression and should be covered by a tested negative-case suite for each frontend.

### Request logging

The admin UI's HTTP requests view records method, route, status, Accept / Content-Type negotiation and timings. Of the `Authorization` header it keeps only the scheme (`Bearer`), never the token (`src/dicomweb/server/request_log.rs`, with a test that asserts this). That closes the obvious way a token could reach a log or a screen.

---

[← Findings — DIMSE](03_findings_dimse.md) | Next: [Findings — FHIR →](05_findings_fhir.md)
