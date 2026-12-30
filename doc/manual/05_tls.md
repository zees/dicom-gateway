# TLS

The gateway supports TLS on all endpoints. A single certificate covers both frontends; individual backends have independent TLS settings.

---

## Frontend TLS (DIMSE SCP + DICOMWeb, shared certificate)

```toml
[frontend]
tls_cert         = "/path/to/cert.pem"   # PEM certificate chain
tls_key          = "/path/to/key.pem"    # PEM private key
tls_version_mode = "tls_1_3"            # tls_1_3 (default) | tls_1_3_with_fallback_1_2 | tls_1_2
```

When `tls_cert` and `tls_key` are set, both the DIMSE SCP and the DICOMWeb HTTP server use this certificate. Omit both to run without TLS.

To enable TLS on only one of the two frontends, use the override flags:

```toml
[frontend]
tls_cert             = "/path/to/cert.pem"
tls_key              = "/path/to/key.pem"
tls_dimse_enabled    = true   # explicitly enable/disable DIMSE-TLS
tls_dicomweb_enabled = false  # keep DICOMWeb on plain HTTP
```

The IANA well-known port for DICOM-TLS is **2762**. Plain DICOM uses **11112**.

### Client-certificate authentication (mTLS)

The admin UI's Clients page runs a CA of its own and sets `tls_client_ca` and `tls_crl` when it issues the first client certificate. See [Onboarding clients](09_clients.md). The keys below are what it writes, and what you set by hand for a CA of your own.

Inbound connections can be authenticated by client certificate, per listener:

```toml
[frontend]
tls_cert                 = "/path/to/cert.pem"
tls_key                  = "/path/to/key.pem"
tls_client_ca            = "/path/to/clients-ca.pem"  # CA bundle the client certs are verified against
tls_client_auth_dimse    = "required"                 # off (default) | optional | required
tls_client_auth_dicomweb = "required"
```

* `required` rejects the TLS handshake unless the client presents a certificate that verifies against `tls_client_ca`.
* `optional` requests and verifies a certificate when one is presented, but still accepts connections without one — useful while migrating a mixed client population. An *invalid* certificate is always rejected.
* Verification is transport-level: a rejected certificate terminates the connection before any DICOM association or HTTP request is processed.
* With `[auth] bind_identity` on (the default), a certificate presented together with a token must name the token's AE title as its CN. See [Identity binding](09_clients.md#identity-binding). The certificate is not matched against `allowed_callers`.
* `tls_crl` names a PEM file of certificate revocation lists. A client certificate listed in it is refused at the handshake. A CRL only speaks for its own issuer: certificates from a CA without a CRL there are not refused for want of one.
* The configuration fails closed: setting a `tls_client_auth_*` mode without `tls_client_ca`, without `tls_cert`/`tls_key`, or with that listener's TLS disabled is a startup error.

---

## Backend DICOMWeb TLS

TLS is enabled automatically when `base_url` starts with `https://`. The OS trust store is used for CA verification by default.

```toml
[dicomweb]
base_url = "https://pacs.example.org/wado"
```

For a custom CA or mutual TLS:

```toml
[dicomweb]
base_url        = "https://pacs.example.org/wado"
tls_server_name = "pacs.example.org"        # SNI override (optional)
tls_ca_cert     = "/path/to/ca.pem"         # custom CA; default: OS trust store
tls_client_cert = "/path/to/client.pem"     # mutual TLS client certificate
tls_client_key  = "/path/to/client.key"     # mutual TLS private key
```

---

## Backend DIMSE-TLS

TLS is enabled by setting `tls_server_name` in `[dimse_client]`:

```toml
[dimse_client]
host            = "pacs.example.org"
port            = 2762
tls_server_name = "pacs.example.org"   # SNI hostname; presence enables DICOM-TLS
tls_ca_cert     = "/path/to/ca.pem"    # optional: custom CA (default: OS trust store)
tls_client_cert = "/path/to/cert.pem"  # optional: mutual TLS
tls_client_key  = "/path/to/key.pem"
```

---

## C-MOVE destination TLS

Each `[[move_destinations]]` entry has its own TLS settings:

```toml
[[move_destinations]]
ae_title        = "SECURE_WORKSTATION"
host            = "workstation.example.org"
port            = 2762
tls_server_name = "workstation.example.org"   # presence enables DICOM-TLS
tls_ca_cert     = "/etc/certs/ca.pem"          # optional
tls_client_cert = "/etc/certs/me.pem"          # optional: mutual TLS
tls_client_key  = "/etc/certs/me.key"
```

---

## ATNA strict mode

IHE ATNA's Authenticate Node transaction (ITI-19) asks that every connection carrying patient data be TLS with **mutual** certificate authentication. `[atna] enforce = true` makes the gateway check this for its whole configuration:

```toml
[atna]
enforce = true
```

With it, a configuration that does not meet ITI-19 does not start, and the configuration editor refuses to save it. The message lists every connection at once, each with the key to change:

```
[atna] enforce = true requires mutually authenticated TLS on every connection carrying patient data (IHE ITI-19):
  - the DIMSE listener accepts callers without a certificate: set [frontend] tls_client_auth_dimse = "required"
  - [dicomweb] has no client certificate: set tls_client_cert and tls_client_key
```

Without `enforce`, nothing about TLS changes, and the audit trail can be used on its own.

### What strict mode requires

| Connection | Required |
|---|---|
| DIMSE listener (`frontend.mode` `dimse` or `both`) | TLS, and `tls_client_auth_dimse = "required"` |
| DICOMweb listener (`dicom_web` or `both`) | TLS, and `tls_client_auth_dicomweb = "required"` |
| Admin UI on a non-loopback `bind_addr` | `tls_cert` / `tls_key`, and `require_client_cert = true`. A loopback admin UI is accepted as it is |
| Archive browser | A loopback `browser_bind_addr`: it has neither TLS nor a login |
| DICOMweb backend | An `https://` `base_url`, and `tls_client_cert` / `tls_client_key` |
| DIMSE backend | TLS, and `tls_client_cert` / `tls_client_key` |
| Every `[[move_destinations]]` entry | `tls_server_name` when it has a `host`, an `https://` `send_rs_url` when it has one, and a client certificate either way |
| Remote FHIR endpoint (`[fhir] mode = "remote"`) | An `https://` endpoint and a client certificate; an `https://` OAuth `token_endpoint` |
| Audit Record Repository (`[atna.audit]`) | `transport = "tls"`, a `tls_ca_cert`, and a client certificate (its own, or `[frontend] tls_cert`) |

One path cannot be checked in the configuration: the C-MOVE auto-route `RET<port>` connects back to the caller without TLS. Under `enforce` such a C-MOVE is refused with status `A801` (Move Destination unknown), logged at `warn`, and recorded as a Security Alert.

Under `enforce` the admin UI's Audit page is also limited to accounts with `audit_reader = true`; see [Audit Log](12_audit_log.md#who-may-read-it).

### A complete example

An archive with both frontends, an admin UI reachable on the network, one move destination, and an ARR. One certificate identifies the gateway on all its connections; client certificates are checked against the site CA.

```toml
[frontend]
mode                     = "both"
tls_cert                 = "pki/gateway.pem"
tls_key                  = "pki/gateway.key"
tls_version_mode         = "tls_1_3_with_fallback_1_2"
tls_client_ca            = "pki/site-ca.pem"
tls_client_auth_dimse    = "required"
tls_client_auth_dicomweb = "required"

[frontend.dicomweb]
bind_addr = "0.0.0.0:443"

[backend]
mode = "archive"

[archive]
dir = "archive"

[admin]
enabled             = true
bind_addr           = "0.0.0.0:8443"
tls_cert            = "pki/admin.pem"
tls_key             = "pki/admin.key"
require_client_cert = true
tls_client_ca       = "pki/operators-ca.pem"

[[admin.users]]
name          = "auditor"
password_hash = "$argon2id$..."
audit_reader  = true

[[move_destinations]]
ae_title        = "VIEWER"
host            = "viewer.example.org"
port            = 2762
tls_server_name = "viewer.example.org"
tls_ca_cert     = "pki/site-ca.pem"
tls_client_cert = "pki/gateway.pem"
tls_client_key  = "pki/gateway.key"

[atna]
enforce            = true
audit_source_id    = "GATEWAY01"
enterprise_site_id = "Example Hospital"

[atna.repository]

[atna.audit]
host        = "arr.example.org"
port        = 6514
transport   = "tls"
tls_ca_cert = "pki/site-ca.pem"
# tls_client_cert / tls_client_key default to [frontend] tls_cert / tls_key
```

In gateway mode, run one frontend (`[frontend] mode = "dimse"` or `"dicom_web"`; both together need the local archive), and replace `[backend]` and `[archive]` with the backend's section and a client certificate:

```toml
[backend]
mode = "dicom_web"

[dicomweb]
base_url        = "https://pacs.example.org/dicomweb"
tls_ca_cert     = "pki/site-ca.pem"
tls_client_cert = "pki/gateway.pem"
tls_client_key  = "pki/gateway.key"
```

`enforce` does not require `[atna.audit]`: a configuration with only the local repository, or with no audit trail at all, passes. In gateway mode the gateway's records belong in the site's ARR; configure `[atna.audit]` there.

### Protocol versions and cipher suites

All three `tls_version_mode` values offer TLS 1.2 or later; connections to backends, move destinations and the ARR offer TLS 1.3 and 1.2. TLS 1.0 and 1.1 are never offered.

TLS is `rustls`. It offers only ECDHE key exchange with AES-GCM or ChaCha20-Poly1305, the suites BCP 195 recommends. It cannot offer `TLS_RSA_WITH_AES_128_CBC_SHA`, the old DICOM and ATNA baseline suite: a peer that speaks only that suite cannot connect to the gateway, with or without `enforce`.

### Behind a reverse proxy

A DICOMweb or admin listener behind a reverse proxy that does TLS on the same host is plain HTTP on loopback, and `enforce` refuses it today. A proxy on another host works when it connects to a TLS listener with a client certificate of its own; the audit records then name the proxy, not the end client. Support for proxies on the same host is planned (plan 43, amendment).

---

## Renewing certificates

The gateway reads its certificates at startup. When a certificate file is replaced, for example by an EST client that renews it, the gateway notices and restarts itself, the same way it does when `config.toml` changes. The renewing side needs no script, API call or right to control the service: it only replaces the files.

### What the renewing service has to do

- Replace the files **at the same paths** that `config.toml` names.
- Write **PEM**. EST (RFC 7030) delivers PKCS#7, so it has to be converted.
- Put the **whole chain** in the certificate file: the gateway's certificate first, then any intermediate CAs.
- Write the private key **unencrypted**, readable by the gateway's service account and by nobody else who does not need it.
- Preferably write each file to a temporary file in the same folder and rename it into place.

Peers that trust the gateway's exact certificate rather than the CA that issued it reject the renewed certificate. Switch them to the CA before the first renewal.

### What happens on a renewal

The gateway reads the watched files every 10 seconds. Once two reads in a row agree and differ from what it started with, it builds every TLS configuration from the new files, as a startup would. If that succeeds, it logs `Certificate files changed — restarting` with the names of the changed files and the new frontend certificate's expiry date, and restarts. A renewal is noticed 10 to 30 seconds after the files are in place; on Windows the SCM adds its restart delay.

If the new files do not work, the gateway keeps running with the certificates it has loaded and logs one warning: `Certificate files changed but cannot be used`. Typical causes are a certificate written before its new key, a missing or empty file, and a file that is not PEM. It looks again when the files change, so a certificate whose key follows a moment later restarts the gateway once the key is there. A file rewritten with the same contents, or merely touched, changes nothing.

Like a configuration save, a restart waits for open DIMSE associations to finish, with DICOMweb and the admin UI still serving, and then ends admin sessions; see [Operations](06_operations.md#automatic-restarts).

Watched, where the configuration uses them:

| Files | Used when |
|---|---|
| `[frontend]` `tls_cert`, `tls_key` | TLS is on for an active frontend, for `[atna.repository] listen_tls`, or as the fallback client certificate of `[atna.audit]` |
| `[frontend] tls_client_ca` | Client authentication is on for an active frontend, or for `listen_tls`, or as the admin UI's fallback |
| `[admin]` `tls_cert`, `tls_key`, `tls_client_ca` | The admin UI runs with TLS / requires client certificates |
| `[dicomweb]` `tls_ca_cert`, `tls_client_cert`, `tls_client_key` | The DICOMweb backend is in use |
| `[fhir]` `tls_ca_cert`, `tls_client_cert`, `tls_client_key`, `[fhir.oauth] tls_ca_cert` | Remote FHIR push |
| `[atna.audit]` `tls_ca_cert`, `tls_client_cert`, `tls_client_key` | The audit sender uses TLS |

Not watched:

- **`[dimse_client]` and `[[move_destinations]]` certificates.** They are read again for every new association, so a renewed file is used without a restart.
- **`[pki]` files.** They issue client certificates and are read when they do.
- **`[frontend] tls_crl`.** CAs reissue CRLs on a schedule, often daily, and each would interrupt running transfers. The CRL the Clients page writes comes with a configuration save, which restarts the gateway anyway. **A CRL of your own CA needs a restart** to take effect.

A part that already could not use its certificates at startup, such as an admin UI that did not start, does not hold back a renewal of the others.

---

## Generating a self-signed certificate (for testing)

On a desktop, use the tray's **Certificate** menu: **Frontend listeners…** creates a pair for the DIMSE and DICOMWeb listeners, **Admin UI…** one for the browser admin UI. Both write the files next to the configuration and set the paths in it, and both work while the instance is stopped. See [Certificates from the tray](06_operations.md#certificates-from-the-tray).

On a server without a desktop, use `openssl`:

```bash
openssl req -x509 -newkey rsa:4096 -days 365 -nodes \
  -keyout key.pem -out cert.pem \
  -subj "/CN=dicom-gateway" \
  -addext "subjectAltName=IP:127.0.0.1,DNS:dicom-gateway.example.org"
```

![Certificate dialog](images\certificate_dialog.png)

## Trusting a backend's certificate

When a backend presents a certificate from a CA the gateway does not know, the admin UI's **Test connection** fails and shows that certificate with a **Trust & retry** button. It writes the chain as a CA file next to the configuration and fills in the CA certificate field. See [Testing a connection](06_operations.md#testing-a-connection).
