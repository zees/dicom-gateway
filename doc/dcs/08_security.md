# 8 Security

## 8.1 Introduction

The DICOM Broker supports encrypted transport for all network interfaces using TLS. Both DICOM-TLS (PS3.15) for the DIMSE SCP/SCU and HTTPS for the DICOMWeb HTTP server and client are supported. Authentication is limited to certificate-based mutual TLS (mTLS); no username/password or token-based authentication is implemented.

## 8.2 External Network Requirements

- The broker and its peers must be reachable over TCP/IP.
- For DICOM-TLS, the broker's certificate must be trusted by the connecting SCU, and vice versa for mTLS.
- For HTTPS, standard PKI trust chains apply. A custom CA certificate can be provided when using self-signed certificates.
- No time synchronization (NTP) requirement is enforced by the broker itself.

## 8.3 TCP Port Configuration

| Interface | Default Port | Configurable |
|-----------|-------------|--------------|
| DIMSE SCP (TCP) | 11112 | Yes (`frontend.scp.port`) |
| DICOMWeb HTTP(S) | 8080 | Yes (`frontend.dicomweb.bind_addr`) |
| DIMSE SCU backend | configurable | Yes (`dimse_client.port`) |
| DICOMWeb backend | derived from `base_url` | Yes (`dicomweb.base_url`) |

## 8.4 DICOM Security Profiles Support

### 8.4.1 Secure Use and User Identity Profiles

User Identity Negotiation (PS3.7 Annex D) is not implemented. The broker accepts any calling AE title (subject to optional allowlist filtering in archive mode).

### 8.4.2 Secure Transport Connection Profiles

The broker supports the following PS3.15 Annex B profiles:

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
- Inbound (SCP): client certificates are not required. If presented, they are accepted but not verified against a CA.
- Outbound (SCU and DICOMWeb client): client certificate and key can be configured per connection (`tls_client_cert`, `tls_client_key`).

### 8.4.3 Media Storage Security Profiles

Not implemented.

### 8.4.4 Attribute Confidentiality Profiles

Not implemented. The broker does not de-identify datasets.

### 8.4.5 Digital Signature Profiles

Not implemented.

### 8.4.6 Additional DICOM Security Profiles

Not implemented.

## 8.5 User Identity Negotiation Support

### 8.5.1 Association Initiation

User identity negotiation is not performed on outbound associations.

### 8.5.2 Association Acceptance

User identity negotiation items in inbound A-ASSOCIATE-RQ are silently ignored.

## 8.6 Web Services Security Features

- HTTPS is supported on the DICOMWeb HTTP frontend (TLS 1.2/1.3).
- HTTPS is supported on the DICOMWeb HTTP backend client (TLS 1.2/1.3, with optional custom CA and mTLS client certificate).
- HTTP authentication (Basic Auth, Bearer token, OAuth 2.0) is not implemented. If authentication is required, a reverse proxy (e.g., nginx) must be placed in front of the broker.
- CORS headers are not emitted. Cross-origin browser access requires a reverse proxy.

## 8.7 Other Security Features

### 8.7.1 Media Storage Security

Not applicable (media services not implemented).

### 8.7.2 Network Security

- Optional AE title and source IP allowlisting is available in archive mode (`archive.accept_any_aet = false`, `archive.allowed_callers`). Associations from non-allowlisted callers are terminated with A-ABORT after the UL association is established.
- No firewall rules are configured by the broker; port access control is the responsibility of the operating system and network infrastructure.

### 8.7.3 Other Security Features

The broker logs all inbound associations, DIMSE commands, and HTTP requests with peer address and relevant UIDs at configurable log levels.
