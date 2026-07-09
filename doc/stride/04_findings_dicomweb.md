# Findings — DICOMWeb HTTP

The DICOMWeb frontend exposes QIDO-RS, WADO-RS, and STOW-RS over HTTP (optionally HTTPS), served by an Axum router (`src/dicomweb/server/`). On the backend, `src/dicomweb/client/` is a `reqwest`-based HTTPS client that talks to upstream DICOMWeb servers. The two share the gateway's TLS plumbing in `src/backend/tls.rs`.

DICOMWeb's threat profile differs from DIMSE in three structurally important ways: (a) TLS is the default transport in real deployments and `rustls` is the only TLS stack, (b) authentication is by HTTP Bearer header, which is a widely-deployed and well-tooled pattern, and (c) the request surface is an HTTP API with a standard parser stack and a multipart body parser, which brings its own set of considerations.

## STRIDE Profile

| STRIDE | Dictionary refs | Manifestation in the gateway |
|---|---|---|
| Spoofing | `S2`, `S4`, `S10`, `S17` | TLS is opt-in (no TLS = `http://` listener). When TLS is enabled, `rustls` performs standard server verification; `src/backend/tls.rs` supports custom CAs and certificate pinning for the *outbound* client. Bearer-token authentication is opt-in; when off, all requests are accepted. |
| Tampering | `T3`, `T4`, `T9`, `T11`, `T13`, `T16` | STOW-RS accepts user-supplied DICOM objects as multipart `application/dicom`. The objects are forwarded to the configured backend. DICOM SOP/Series/Study UIDs from incoming objects are passed through `sanitize_uid` (`src/archive/store.rs`) before being used in any filesystem path, mitigating path traversal. SQL is parameterised. |
| Repudiation | `R3`, `R7`, `R8` | The gateway logs request method, route, and where applicable SOP UID; it does not produce signed access records. No CSRF token; CSRF is generally not a concern for a Bearer-token API consumed by services, but is relevant for any browser-facing tools that ride on the same listener. |
| Information Disclosure | `I1`, `I2`, `I4`, `I9`, `I12`, `I17` | If TLS is disabled, QIDO-RS query results and WADO-RS payloads are cleartext PHI. Error responses returned to the client should not embed internal paths or stack traces — this is a property the codebase appears to satisfy (error mapping in `src/error.rs`), but it is worth keeping as a continuous review item rather than a one-off check. |
| Denial of Service | `D3`, `D12`, `D13` | The Axum frontend has no built-in rate limit, body-size cap is implicit in the `multer` defaults, and a malformed multipart body that the parser handles slowly translates directly to thread-time on the gateway. The backend retry/timeout policy bounds upstream-failure amplification but the inbound side is largely open. |
| Elevation of Privilege | `E10`, `E11`, `E17` | Token comparison is non-constant-time (see [§3](03_findings_dimse.md)). Tokens are forwarded transparently to backends; expiry / revocation policy is the *operator's* concern via the `[auth.clients]` list — there is no per-token expiry inside the gateway. |

## Details

### Authentication is opt-in and pass-through

When `[auth]` is present, the DICOMWeb frontend middleware (`src/dicomweb/server/auth.rs`) requires a Bearer token, hashes it with SHA-256, and looks the hash up in the `[auth.clients]` list. The resulting AE-title binding is attached to the request context. When `[auth]` is absent, the middleware inserts a `None` token and lets the request through. This is intentional — deployments behind a network boundary may not want to operate the token list — but it means the *secure-by-default* property is not satisfied at the frontend.

The presented Bearer token is forwarded as-is to the configured backend (DIMSE peer, DICOMWeb server, FHIR server) so that the upstream can apply its own policy. The gateway neither mints nor refreshes tokens; it is a relay.

### TLS termination and outbound TLS

TLS for inbound connections uses `rustls` with the certificate and private key paths in `[frontend.tls]`. The same key material is shared between the DIMSE-TLS and DICOMWeb-HTTPS listeners when `frontend.mode = "both"` (see [README](../../README.md)). For outbound, `src/backend/tls.rs` builds a `reqwest` client with custom-CA support and an explicit pinning verifier. mTLS is supported by configuring a client certificate alongside the trust roots.

Two STRIDE-relevant observations:

- **Inbound TLS does not require client certificates.** A `[frontend.tls.client_ca]` knob would enable mTLS at the frontend and is a natural complement to `[auth]` for high-assurance deployments. Without it, the gateway relies on `[auth]` alone for client identification — and `[auth]` is itself opt-in.
- **Outbound pinning is per-backend.** Operators who use pinning must keep pin material in sync with upstream certificate rotation, or the gateway will fail closed at exactly the wrong moment (`D6`).

### STOW-RS upload surface

STOW-RS accepts an entire DICOM dataset as multipart body parts. From STRIDE:

- `T3` / `T11`: the gateway stores or forwards what it receives. If `[auth]` is absent, any reachable client can inject DICOM objects into the downstream archive or PACS. Operators must combine `[auth]` with a network ACL.
- `D12` / `D13`: there is no global request-size cap configured. A small number of very large multipart bodies can occupy memory and thread time before the parser rejects them. A configurable `max_request_size` would close this cleanly.

### Error responses

The gateway maps internal errors to structured HTTP responses in `src/error.rs`. The body of the response should remain free of filesystem paths, SQL fragments, and dependency stack traces; STRIDE `I12` (Error-handling information disclosure) is not currently triggered by the code paths reviewed but is a recurring class of regression and should be covered by a tested negative-case suite for each frontend.

### No CSRF, no CORS

The DICOMWeb frontend is intended to be consumed by services that authenticate with a Bearer token and that present an `Authorization` header explicitly. There is no built-in CORS allow-list and no anti-CSRF token. This is correct for a service-to-service API and consistent with how DICOMWeb is normally deployed. If a future iteration adds a browser-based UI on the same listener, both controls become relevant (`R8`, `T12`).

---

[← Findings — DIMSE](03_findings_dimse.md) | Next: [Findings — FHIR →](05_findings_fhir.md)
