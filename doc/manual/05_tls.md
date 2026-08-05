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
* Verification is transport-level: a rejected certificate terminates the connection before any DICOM association or HTTP request is processed. The certificate identity is not matched against `allowed_callers` or `[auth]` clients.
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

## Generating a self-signed certificate (for testing)

```bash
openssl req -x509 -newkey rsa:4096 -days 365 -nodes \
  -keyout key.pem -out cert.pem \
  -subj "/CN=dicom-gateway" \
  -addext "subjectAltName=IP:127.0.0.1,DNS:dicom-gateway.example.org"
```

> _**[Screenshot needed]** — Config GUI TLS tab: certificate path field, key path field, TLS version selector, per-frontend enable/disable toggles._
