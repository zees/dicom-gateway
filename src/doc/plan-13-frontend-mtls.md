# Plan 13 — mTLS (client-certificate authentication) on the frontends

> **Status: implemented.** See "Implementation notes" at the end for where
> the result differs from this plan — most notably, the local-FHIR loopback
> concern (G5, validation rule 4) turned out to be unfounded.

## Motivation

Both frontend listeners terminate TLS with `.with_no_client_auth()` — the
server never sends a CertificateRequest, so connecting clients cannot be
authenticated by certificate at all:

* DIMSE SCP: `build_server_tls` (src/dimse/scp/run.rs:143-146)
* DICOMWeb HTTPS: `build_https_tls_config` (src/dicomweb/server/mod.rs:266-269)

Outbound connections already support mTLS as a *client*
(`tls_client_cert`/`tls_client_key` on the DIMSE SCU, the DICOMWeb backend
client and the remote-FHIR client — src/backend/tls.rs:128). What is missing
is the *server* side: verifying client certificates against a configured CA
on the two inbound listeners.

This is STRIDE recommendation #16 (doc/stride/08_recommendations.md:77-79).
It is the strongest identity binding available for deployments that operate a
device PKI, and it complements (or replaces) the JWT `[auth]` layer.

The security DCS currently claims inbound client certificates are "accepted
but not verified" (doc/dcs/08_security.md:56) — that wording is wrong either
way (with `no_client_auth` clients are never asked for a certificate) and
must be corrected as part of this plan.

---

## Current state — what the implementation looks like

### Gateway

* Frontend TLS material is **shared** between both listeners:
  `frontend.tls_cert`, `frontend.tls_key`, `frontend.tls_version_mode`, with
  per-listener enable flags `tls_dimse_enabled` / `tls_dicomweb_enabled`
  (`FrontendConfig`, src/config.rs:71-120).
* The two `build_server_tls` / `build_https_tls_config` functions are
  **duplicates** (identical PEM loading + `ServerConfig` construction) in
  src/dimse/scp/run.rs:126-147 and src/dicomweb/server/mod.rs:249-270.
* DIMSE: the shared `Arc<rustls::ServerConfig>` is handed to dicom-ul's
  `ServerAssociationOptions::tls_config(...).establish_tls(socket)`
  (src/dimse/scp/handler.rs:102-105). Client-cert verification therefore
  happens inside the rustls handshake; a rejected certificate surfaces as an
  `establish_tls` error, which `handle_connection` already logs.
* DICOMWeb: `axum_server::bind_rustls(addr, RustlsConfig::from_config(...))`
  (src/dicomweb/server/mod.rs:189-209). Same story — verification is done by
  rustls during the handshake. axum-server does **not** expose the peer
  certificate to request handlers, so per-request identity extraction would
  need a custom acceptor (explicitly out of scope, see below).
* **Fallback hazard:** when TLS is enabled but cert/key are missing, both
  listeners currently *warn and fall back to plaintext*
  (src/dimse/scp/run.rs:48-56, src/dicomweb/server/mod.rs:211-228). With
  client auth configured, such a fallback would silently drop authentication
  entirely — it must become a hard error (fail closed).
* **Loopback interaction:** in local-FHIR mode the FHIR backend calls the
  gateway's own DICOMWeb frontend via `fhir.dicomweb_endpoint_url`.
  `FhirConfig` has `tls_ca_cert` but **no client-cert fields**
  (src/config.rs:180-191) — if the DICOMWeb frontend requires client certs,
  the loopback client cannot connect.

### Config GUI (`dicom-gateway-config`)

* Frontend edit model: `FrontendEdit` in src/bin/config_gui/models.rs:31-35
  (`tls_version_mode`, `tls_dimse_enabled`, `tls_dicomweb_enabled`,
  `tls_cert`, `tls_key`).
* Load from TOML: src/bin/config_gui/app.rs:105-114; save:
  app.rs:339-348; save-time warnings: `frontend_tls_config_warnings`
  (app.rs:788-798).
* Rendering: "TLS settings (shared)" grid in
  src/bin/config_gui/render.rs:176-216, per-listener enable checkboxes at
  render.rs:128 and render.rs:173.
* The GUI can already generate self-signed server certs via rcgen 0.14
  (`create_self_signed_cert_and_key`, src/bin/config_gui/utils.rs:100-172,
  dialog in dialogs.rs:20).
* The GUI echo tests target the *backends*, not the frontends, and already
  support client certs — unaffected.

---

## Design

### Configuration surface

Follow the existing flat `frontend.tls_*` key convention (the STRIDE text
suggested a `[frontend.tls]` sub-table, but the codebase uses flat keys —
stay consistent):

```toml
[frontend]
tls_cert = "server.pem"
tls_key  = "server.key"
# NEW:
tls_client_ca = "clients-ca.pem"          # PEM bundle of CA(s) that sign client certs
tls_client_auth_dimse    = "required"     # "off" (default) | "optional" | "required"
tls_client_auth_dicomweb = "required"     # "off" (default) | "optional" | "required"
```

* `tls_client_ca` is shared between both listeners, mirroring how
  `tls_cert`/`tls_key` are shared.
* Per-listener modes because DIMSE and HTTP populations differ in practice
  (e.g. modality PKI on DIMSE, JWT-authenticated apps on HTTP).
* `optional` (request a certificate, verify it if presented, allow
  connections without one) exists for migration windows and mixed client
  populations; `required` rejects the handshake without a valid client cert.

Rustls mapping (`WebPkiClientVerifier`, rustls 0.23):

| mode       | verifier                                              |
|------------|-------------------------------------------------------|
| `off`      | `.with_no_client_auth()` (unchanged)                  |
| `optional` | `WebPkiClientVerifier::builder(roots).allow_unauthenticated().build()` |
| `required` | `WebPkiClientVerifier::builder(roots).build()`        |

### Semantics and validation (fail closed)

At config load / startup:

1. `tls_client_auth_* != off` **requires** `tls_client_ca` to be set,
   readable, and to parse to ≥ 1 certificate → otherwise startup error.
2. `tls_client_auth_dimse != off` requires `dimse_tls_enabled()` (and
   likewise for dicomweb) → otherwise startup error (client auth over
   plaintext is meaningless).
3. When client auth is enabled for a listener, the existing
   "TLS enabled but material missing → warn + plaintext fallback" paths
   become **hard errors** for that listener.
4. `tls_client_auth_dicomweb != off` **and** local-FHIR mode enabled
   requires `fhir` loopback client-cert material (see step G5) → otherwise
   startup error with a message explaining the loopback.

Scope decision: this plan delivers **transport-level authentication only**.
The verified client identity (CN/SAN) is *not* mapped to `allowed_callers`,
JWT claims, or per-request context — dicom-ul does not expose the peer
certificate of an established association, and axum-server would need a
custom `Accept` implementation to inject peer certs into request extensions.
Both are follow-ups (see "Out of scope"). CRL/OCSP revocation checking is
likewise out of scope (`WebPkiClientVerifier` supports CRLs if wanted later).

---

## Steps — gateway

### G1 — Config model

`src/config.rs`:

* New enum `FrontendClientAuthMode { Off (default), Optional, Required }`
  with serde renames `off` / `optional` / `required`.
* `FrontendConfig`: add `tls_client_ca: Option<PathBuf>`,
  `tls_client_auth_dimse: FrontendClientAuthMode` (serde default),
  `tls_client_auth_dicomweb: FrontendClientAuthMode` (serde default).
* Helper `fn client_auth_for(&self, listener) -> FrontendClientAuthMode` or
  two accessors mirroring `dimse_tls_enabled()`.

### G2 — Shared TLS builder (removes duplication)

New module `src/frontend_tls.rs` (or a `tls` submodule under an existing
frontend-shared location):

```rust
pub fn build_server_tls(
    cert_path: &Path,
    key_path: &Path,
    protocol_versions: &'static [&'static SupportedProtocolVersion],
    client_auth: FrontendClientAuthMode,
    client_ca_path: Option<&Path>,
) -> Result<rustls::ServerConfig>
```

* Loads cert chain + key exactly as today.
* For `Optional`/`Required`: load `client_ca_path` PEM into a
  `RootCertStore`, error if it yields zero certificates, build the
  `WebPkiClientVerifier` per the table above, use
  `.with_client_cert_verifier(verifier)` instead of
  `.with_no_client_auth()`.
* Both `src/dimse/scp/run.rs` and `src/dicomweb/server/mod.rs` delete their
  local copies and call this.

### G3 — DIMSE SCP wiring

`src/dimse/scp/run.rs`:

* Pass the client-auth mode + CA path into the shared builder.
* When `tls_client_auth_dimse != off` and cert/key are missing, return an
  error instead of the current warn-and-plaintext fallback (run.rs:48-56).
* Startup log line gains the client-auth mode:
  `"DICOM SCP listening (TLS, client auth: required)"`.
* No handler changes: a failing client handshake surfaces as an
  `establish_tls` error already logged by `handle_connection`.

### G4 — DICOMWeb server wiring

`src/dicomweb/server/mod.rs`:

* Same three changes: shared builder with client-auth params, hard error
  instead of HTTP fallback when client auth is on but material is missing
  (mod.rs:211-228), log line gains the mode.

### G5 — Local-FHIR loopback client cert

`src/config.rs` `FhirConfig`: add `tls_client_cert: Option<PathBuf>` and
`tls_client_key: Option<PathBuf>`; `src/fhir/mod.rs`: pass them into the
loopback/remote reqwest client the same way the DICOMWeb backend client does
(src/backend/tls.rs:128). This both fixes the loopback interaction and adds
outbound-mTLS parity for remote FHIR servers.

### G6 — Startup validation

Wherever config cross-validation happens at startup (main.rs config load
path), add the four fail-closed rules from the Design section with
actionable error messages.

### G7 — Tests

* Unit tests for the shared builder: `off`/`optional`/`required`, missing CA
  file, empty CA file, CA with multiple certs.
* Integration-style test for each listener using rcgen-generated material
  (dev-dependency; rcgen is already in the workspace for the GUI):
  * `required` + valid client cert → association / HTTP request succeeds;
  * `required` + no client cert → handshake rejected;
  * `required` + cert from the wrong CA → handshake rejected;
  * `optional` + no client cert → succeeds.
  The existing dicomweb server test setup (src/dicomweb/server/tests) and
  SCP handler tests show the harness patterns to follow.

### G8 — Documentation

* doc/dcs/08_security.md: fix line 56 ("accepted but not verified" →
  describe the three modes and CA verification); update the mTLS section and
  the conformance table.
* doc/dcs/06_configuration.md: add the three new `[frontend]` keys and the
  two new `[fhir]` keys.
* doc/stride/08_recommendations.md: mark recommendation #16 implemented
  (note the key naming deviation from the suggestion).
* architecture/arc42/08_crosscutting_concepts.md: update the TLS concept.

---

## Steps — config GUI

### C1 — Model + load/save

* `FrontendEdit` (models.rs:31): add `tls_client_ca: String`,
  `tls_client_auth_dimse: usize`, `tls_client_auth_dicomweb: usize`
  (index into `["off", "optional", "required"]`, new const next to
  `FRONTEND_TLS_VERSION_MODE_LABELS`).
* Load (app.rs:105-114): map the new config fields.
* Save (app.rs:339-348): `set_optional_str(t, "tls_client_ca", ...)` and
  write the mode strings; **omit** the `tls_client_auth_*` keys when `off`
  to keep existing TOMLs untouched.
* `FhirEdit`: add `tls_client_cert` / `tls_client_key` strings, load/save in
  the `[fhir]` block (app.rs:524-559; for local mode too, not just remote).

### C2 — Rendering

* "TLS settings (shared)" grid (render.rs:180-213): add a
  "Client CA (mTLS)" row — text field + `…` file picker, same pattern as the
  Cert/Key rows.
* Next to each per-listener TLS checkbox (render.rs:128 for DIMSE,
  render.rs:173 for HTTP): a "Client cert auth" ComboBox
  (off/optional/required), greyed out (`ui.add_enabled`) while the listener's
  TLS checkbox is unchecked.
* FHIR panel: two path rows for the loopback client cert/key, shown when
  local-FHIR is enabled; a short hint when DICOMWeb client auth is
  `required` ("frontend requires client certificates — configure the
  loopback client certificate here").

### C3 — Save-time validation

Extend `frontend_tls_config_warnings` (app.rs:788-798) to mirror the
gateway's fail-closed rules as warnings:

* client auth ≠ off but `tls_client_ca` empty / file missing / not parseable
  as PEM certificates (parse eagerly with rustls-pemfile for immediate
  feedback);
* client auth ≠ off while the listener's TLS checkbox is off;
* DICOMWeb client auth ≠ off + local FHIR enabled + loopback client cert/key
  empty.

### C4 — (Nice-to-have) client-PKI generator

The GUI already generates self-signed server certs (dialogs.rs:20,
utils.rs:100). Add a sibling dialog "Create client CA + client certificate":
rcgen 0.14 can create a CA (`CertificateParams` with
`is_ca = IsCa::Ca(...)`) and sign a client cert against it
(`params.signed_by(...)`, EKU *clientAuth*). Writes `clients-ca.pem` (wired
into `tls_client_ca`), plus `client.pem`/`client.key` for distribution to a
peer — and for the local-FHIR loopback fields. This makes the feature
testable without an external PKI. Can ship separately from C1-C3.

---

## Suggested order

1. G1 + G2 (config + shared builder, unit tests)
2. G3 + G4 + G6 (listener wiring, fail-closed validation)
3. G5 (FHIR loopback client certs)
4. G7 (integration tests)
5. C1-C3 (GUI)
6. G8 (docs) — the 08_security.md wording fix can land with step 2
7. C4 (client-PKI generator) — optional follow-up

## Out of scope (documented follow-ups)

* **Identity mapping**: using the verified client-cert CN/SAN as caller
  identity (e.g. binding to `allowed_callers` on DIMSE, or satisfying
  `[auth]` on HTTP). Requires dicom-ul upstream support for exposing peer
  certificates, and a custom axum-server `Accept` implementation to inject
  peer certs into request extensions.
* **Revocation** (CRL files / OCSP). `WebPkiClientVerifier` accepts CRLs;
  add a `tls_client_crl` key later if needed.
* Separate client CAs per listener (shared CA mirrors the shared server
  cert; split only if a real deployment needs it).

---

## Implementation notes (what differs from the plan above)

* **The local-FHIR loopback concern was unfounded.** `fhir.dicomweb_endpoint_url`
  is only *embedded* in ImagingStudy resources for external consumers
  (src/main.rs `with_fhir_endpoint`); the gateway never calls its own
  DICOMWeb frontend, and local-FHIR is served from the same axum router.
  Validation rule 4 and the C2 loopback UI hints were dropped. G5 was
  reduced to its useful remainder: `fhir.tls_client_cert`/`tls_client_key`
  now give the *remote* FHIR push client outbound-mTLS parity with the
  other backend clients (src/fhir/backend_push.rs).
* **Shared builder lives in `src/frontend_tls.rs`** with a
  `for_listener(frontend, listener) -> ServerTls` resolver
  (`Disabled` / `MaterialMissing` / `Enabled`) that centralizes the
  fail-closed rules; both listeners match on it. As a side effect the
  DICOMWeb material-missing HTTP fallback now uses
  `into_make_service_with_connect_info` like the other serve paths
  (previously it silently lost `ConnectInfo`).
* **Tests are in-memory rustls handshakes** (client/server `Connection`
  pairs pumped buffer-to-buffer in `src/frontend_tls.rs` tests) over an
  rcgen-generated PKI, not socket-level listener integration tests: both
  listeners hand the identical `ServerConfig` to their acceptor, so the
  handshake tests exercise the same verification path minus socket
  plumbing. Config-level rules are covered in `src/config.rs` tests.
* **C4 (GUI client-PKI generator) was not implemented** — it remains the
  optional follow-up.
* Docs: in addition to the files listed under G8, the operator manual
  (doc/manual/03_configuration_reference.md, doc/manual/05_tls.md) was
  updated, and doc/dcs/06_configuration.md gained the previously missing
  frontend-TLS parameter table.
