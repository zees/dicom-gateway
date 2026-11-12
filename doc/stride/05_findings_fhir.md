# Findings — FHIR HTTP and Subscriptions

The FHIR frontend (`src/fhir/`) exposes a small slice of FHIR R4 — Patient and ImagingStudy, read and search — alongside `Subscription` for rest-hook delivery. It is only available when the backend is the local archive (see [README](../../README.md)) and mounts on the same listener as the DICOMWeb frontend, sharing TLS, client-certificate settings and (if configured) Bearer-token validation. CORS is not applied to the FHIR routes.

Two threats dominate this surface:

1. **Subscription delivery is a server-side request forgery (SSRF) vector.** A client controls the destination URL of an outbound HTTP request the gateway will subsequently make. Together with SEND-RS ([§4](04_findings_dicomweb.md)), which has the same shape, this is the most exploitable issue in the current codebase.
2. **FHIR Patient and ImagingStudy responses are PHI**, with the same confidentiality concerns as DICOMWeb.

## STRIDE Profile

| STRIDE | Dictionary refs | Manifestation in the gateway |
|---|---|---|
| Spoofing | `S2`, `S3`, `S4`, `S17` | TLS and auth are inherited from the DICOMWeb listener — both opt-in. `S3` (SSRF) is the highest-impact spoofing issue: a Subscription with `channel.endpoint = http://169.254.169.254/...` causes the gateway to issue a request whose source is the gateway host's network identity, bypassing any boundary that trusts the gateway. |
| Tampering | `T9`, `T11`, `T13`, `T16` | Subscription `criteria` and `headers` are accepted from request bodies and reused on outbound POSTs. Header splitting is not possible: `reqwest` rejects names and values containing CR/LF. The subscriber can still set any header, including `Host`, on the request the gateway sends. |
| Repudiation | `R3`, `R7` | With `[atna.audit]` or `[atna.repository]`, Patient and ImagingStudy searches are ATNA Query records. Subscription create / update / delete are not audited; they are logged at info level (sub id, endpoint). |
| Information Disclosure | `I1`, `I2`, `I3`, `I4`, `I9`, `I11` | FHIR responses embed patient demographics and study identifiers — full PHI. Without TLS, the responses are cleartext. Subscription endpoints may themselves be sensitive (they often encode tokens in URL parameters); these are stored in plaintext in the local archive's `fhir_subscriptions` table. |
| Denial of Service | `D3`, `D11`, `D12` | Deliveries for one event run one after another on a `reqwest` client with no timeout, so an endpoint that accepts the connection and never answers stalls every later delivery. A failed delivery marks the subscription `error` but it is still attempted on every later event; there is no retry, circuit breaker or quarantine. |
| Elevation of Privilege | `E10`, `E16` | `E16` (SSRF elevation) is the structural concern: the gateway holds a network position — and possibly stored credentials — that an external caller does not. SSRF lets the caller borrow that position. |

## Details

### Subscription endpoint URLs are not validated against SSRF

`src/fhir/subscription.rs` checks only that `channel.endpoint` is an `http://` or `https://` URL, then stores it. At delivery time the gateway issues a POST to that URL via `reqwest`. There is no check that the resolved host is not:

- **Loopback** (`127.0.0.0/8`, `::1`)
- **Link-local** (`169.254.0.0/16`, `fe80::/10`)
- **IPv4 metadata** (`169.254.169.254`, the cloud-metadata convention)
- **Private** (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`)
- **Unique-local IPv6** (`fc00::/7`)
- **DNS rebinding** (resolution-time check vs. connect-time check)

Concrete consequences:

- A subscriber with the ability to register a subscription can probe the gateway host's localhost services, the local network, and any internal management interface the host can reach.
- On a cloud-hosted deployment the gateway becomes a turnkey way to read the instance metadata endpoint and any IAM credentials it exposes.
- On-prem, the gateway can be used to probe internal HTTP services (admin panels, monitoring endpoints) that trust the gateway host's IP.

This is `S3` and `E16` in the dictionary. With SEND-RS, it is the highest-priority finding in this analysis. On an archive with `[auth]`, only token holders can create subscriptions, which in the reference deployment are trusted vendors; the residual risk there is a leaked token. Without `[auth]`, anyone who can reach the listener can. The mitigation is to filter resolved IPs against a deny-list at *connect* time (so DNS rebinding does not slip past a name-time check) and to default-deny anything that is not a public, routable address. An explicit operator allow-list is appropriate for deployments that need to deliver to an in-cluster service.

### Subscription endpoints are stored in plaintext

The `fhir_subscriptions` table holds the endpoint URL and any operator-supplied headers in plaintext. Bearer tokens that the subscriber wants the gateway to use when delivering — embedded either in headers or in URL parameters — therefore live in the archive at rest with the same protection as the rest of the SQLite file (filesystem permissions only). For `I3` and `I20`, this means rotating gateway storage media is equivalent to rotating those tokens.

### Delivery error handling

When delivery fails, the gateway logs the endpoint URL, HTTP status (if any), and a coarse error, and sets the subscription's status to `error` with that message. The failed notification is not retried, so a transient outage loses it. The subscription is not quarantined either: it is attempted again on every later event, which compounds availability impact (`D11`, `D12`) if a subscriber is permanently broken. A bounded retry budget plus a "disabled until manually re-enabled" transition would close both. The delivery client also needs a timeout: `reqwest::Client::new()` has none, so one silent endpoint blocks the loop indefinitely.

### Forwarded Bearer tokens and FHIR backend

When the gateway is configured to *push* to a FHIR server (the FHIR push mode (`src/fhir/backend_push.rs`)), it can authenticate via OAuth2 (`client_credentials`). The OAuth client secret lives in `config.toml` in plaintext — see [§7](07_findings_platform.md). Tokens obtained from the FHIR server's token endpoint are held in process memory only and are not persisted.

### Read responses are full PHI

`Patient` and `ImagingStudy` responses contain the same demographic and identifier fields the underlying DICOM objects do. TLS is essential for any deployment where the listener is reachable beyond the host. This is `I1` and `I2` in the dictionary, the same threat as on DICOMWeb, surfaced via a different transport.

---

[← Findings — DICOMWeb](04_findings_dicomweb.md) | Next: [Findings — Local Archive →](06_findings_archive.md)
