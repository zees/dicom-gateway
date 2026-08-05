# 8 Security

## 8.1 Introduction

The DICOM Gateway supports encrypted transport for all network interfaces using TLS. Both DICOM-TLS (PS3.15) for the DIMSE SCP/SCU and HTTPS for the DICOMWeb HTTP server and client are supported. Client authentication is available as certificate-based mutual TLS (mTLS) on both frontend listeners (`frontend.tls_client_auth_*`, see 8.4.2), and/or as JWT Bearer token authentication via the `[auth]` configuration section, covering both the DICOMWeb HTTP frontend and the DIMSE SCP frontend.

## 8.2 External Network Requirements

- The gateway and its peers must be reachable over TCP/IP.
- For DICOM-TLS, the gateway's certificate must be trusted by the connecting SCU, and vice versa for mTLS.
- For HTTPS, standard PKI trust chains apply. A custom CA certificate can be provided when using self-signed certificates.
- No time synchronization (NTP) requirement is enforced by the gateway itself.

## 8.3 TCP Port Configuration

| Interface | Default Port | Configurable |
|-----------|-------------|--------------|
| DIMSE SCP (TCP) | 11112 | Yes (`frontend.scp.port`) |
| DICOMWeb HTTP(S) | 8080 | Yes (`frontend.dicomweb.bind_addr`) |
| DIMSE SCU backend | configurable | Yes (`dimse_client.port`) |
| DICOMWeb backend | derived from `base_url` | Yes (`dicomweb.base_url`) |

## 8.4 DICOM Security Profiles Support

### 8.4.1 Secure Use and User Identity Profiles

User Identity Negotiation (PS3.7 Annex D.3.3.7) is supported on both inbound and outbound DIMSE associations when the optional `[auth]` configuration section is present. On inbound associations, the gateway requires `IdentityType = 5 (JWT)` in the User Identity sub-item; associations presenting no User Identity item or an unsupported identity type are rejected with A-ASSOCIATE-RJ (Service User, No Reason Given). On outbound associations to a DIMSE backend, the gateway forwards the validated JWT as a User Identity sub-item (type 5) in the A-ASSOCIATE-RQ. When `[auth]` is absent, inbound User Identity sub-items are silently ignored and outbound associations carry no User Identity sub-item.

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

**Cipher suites:** Delegated to `rustls` defaults; known-weak suites (RC4, 3DES, NULL cipher, anonymous cipher) are not offered. The cipher suite list cannot be manually configured.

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

When `[auth]` is configured and the backend is a DIMSE SCP, the gateway includes a User Identity sub-item (`IdentityType = 5, JWT`) in the outbound A-ASSOCIATE-RQ. The JWT is the same token that was received on the inbound interface — either via `Authorization: Bearer` header (DICOMWeb frontend) or via an inbound DIMSE User Identity sub-item. When `[auth]` is absent, or the backend is not DIMSE, no User Identity sub-item is sent.

### 8.5.2 Association Acceptance

When `[auth]` is configured: User Identity sub-items are required and validated. The JWT in the primary field is hashed (SHA-256) and compared against the registered client list. Invalid or absent tokens result in association rejection. When `[auth]` is absent: User Identity sub-items are silently ignored (backwards-compatible behavior).

## 8.6 Web Services Security Features

- HTTPS is supported on the DICOMWeb HTTP frontend (TLS 1.2/1.3, with optional client-certificate authentication against `frontend.tls_client_ca` — see 8.4.2).
- HTTPS is supported on the DICOMWeb HTTP backend client (TLS 1.2/1.3, with optional custom CA and mTLS client certificate).
- HTTP Bearer token authentication is supported and enforced when `[auth]` is configured. All DICOMWeb endpoints require an `Authorization: Bearer <token>` header; requests without a valid token receive `401 Unauthorized`. The `/health` endpoint (top-level, outside the DICOMWeb mount path) is always exempt and suitable for load-balancer health checks. When `[auth]` is absent, all requests are accepted without authentication.
- CORS headers are not emitted. Cross-origin browser access requires a reverse proxy.

## 8.7 Other Security Features

### 8.7.1 Media Storage Security

Not applicable (media services not implemented).

### 8.7.2 Network Security

- Optional AE title and source IP allowlisting is available in archive mode (`archive.accept_any_aet = false`, `archive.allowed_callers`). Associations from non-allowlisted callers are terminated with A-ABORT after the UL association is established. When JWT authentication is enabled via `[auth]`, a valid JWT is required regardless of source IP or AE title; the `allowed_callers` allowlist is no longer the primary access control gate.
- No firewall rules are configured by the gateway; port access control is the responsibility of the operating system and network infrastructure.

### 8.7.3 Other Security Features

The gateway logs all inbound associations, DIMSE commands, and HTTP requests with peer address and relevant UIDs at configurable log levels.

## 8.8 JWT Client Authentication

When the optional `[auth]` configuration section is present, both the DIMSE SCP and DICOMWeb HTTP frontends enforce token-based authentication.

**Token issuance:** Tokens are HMAC-SHA256 signed JWTs (RFC 7519) generated by the `dicom-gateway-config` GUI. Claims: `sub` (registered AE title label), `iat` (issue timestamp). No expiry (`exp`) is set; tokens are valid indefinitely until manually revoked.

**Token storage:** Only `hex(SHA-256(token_string))` is persisted in the TOML config file. The plaintext token is displayed once at generation time and cannot be recovered. A lost token must be regenerated, which invalidates the previous one.

**Validation:** The presented token string is hashed (SHA-256) and compared against stored hashes. JWT signature is not re-verified at validation time; the signing key is used only at issuance.

**Inbound delivery paths (client → gateway):**

| Interface | Mechanism |
|-----------|-----------|
| DICOMWeb HTTP | `Authorization: Bearer <token>` request header |
| DIMSE SCP | PS3.7 Annex D.3.3.7 User Identity Negotiation, `IdentityType = 5 (JWT)`, token UTF-8 encoded in the primary field |

**Token forwarding (gateway → backend):**

After successful validation, the gateway transparently forwards the token to the backend using the native protocol of that backend:

| Inbound | Backend | Forwarding mechanism |
|---------|---------|----------------------|
| DICOMWeb HTTP Bearer | DIMSE SCP | A-ASSOCIATE-RQ User Identity sub-item, `IdentityType = 5 (JWT)` |
| DIMSE User Identity (JWT) | DICOMWeb HTTP | `Authorization: Bearer <token>` request header |
| Either | Local archive | No forwarding (local store, no remote auth) |

Forwarding is only active when `[auth]` is configured. When auth is disabled, no token is propagated to the backend.

**Limitations (test implementation):**
- Tokens do not expire.
- No token blocklist; revocation requires editing the config file and restarting.
- The HMAC signing key is stored in the TOML config file in plaintext.
- JWT signature is not re-verified on each request.
- Calling AE title is not matched against the token's `sub` claim.
