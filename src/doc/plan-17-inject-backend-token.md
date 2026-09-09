# Plan: Configured Backend Token Injection for Gateway Mode

## Context

[plan-16](plan-16-fix-jwt-access-control.md) established that in gateway mode the frontend never validates a credential — it relays whatever the client presented to the backend target. That fixed the trust-boundary confusion, but it left a gap for clients that cannot present a credential at all.

The driving use case: an **old DIMSE-only client** that does not implement PS3.7 User Identity Negotiation wants to reach a **DICOMWeb server that requires authentication**. Today `extract_jwt_from_assoc` ([handler.rs:158](../dimse/scp/handler.rs)) returns `None` for such a client, that `None` is threaded through `handle_cfind`/`cget`/`cstore` into `backend.find/retrieve/store(…, None)`, and at [wado.rs:107](../dicomweb/client/wado.rs) the `if let Some(tok) = token` guard is skipped — no `Authorization` header is sent and the backend answers 401. The gateway has no way to supply a credential of its own.

This plan lets the operator configure a token on the backend connection, which the gateway presents to the backend on behalf of such clients.

**Design decisions confirmed with the user:**

- **Inject only when the client presented nothing.** A credential presented by the client always takes precedence and is relayed exactly as under plan-16; the configured token is a fallback, used only when the client supplied none. Rationale: several different clients may connect to the same gateway, and one of them may well present its own token — a client that *can* authenticate should keep its own identity toward the backend. The configured token exists for the ones that cannot. So the rule is **relay if the client sent one, else inject**.
- **Both gateway backends**, each in its native mechanism: `Authorization: Bearer` for DICOMWeb, User Identity sub-item (`IdentityType = 5`) for DIMSE SCU. Not applicable to the archive backend, which forwards nothing.
- **The token is opaque.** It is issued by some external service and supplied by the operator at configuration time. It has no relationship to `[auth].secret_key`, which is the HMAC key the Config GUI uses to *mint* archive-mode tokens and is unrelated to both TLS and this feature.
- **Config placement:** on the backend connection sections (`[dicomweb]`, `[dimse_client]`), alongside the existing per-connection credential material (`tls_client_cert` / `tls_client_key`) — explicitly *not* in `[auth]`, which plan-16 scoped to archive mode.

---

## Implementation

### 1. `src/config.rs` — new field on both backend configs

Add to `DicomWebConfig` (~line 386) and `DimseClientConfig` (~line 503):

```rust
/// Fallback token presented to this backend for clients that cannot supply
/// one themselves. Used only when the client presented no credential; a
/// client-presented credential is always relayed in preference to this.
pub auth_token: Option<String>,
```

No `#[serde(default)]` needed — the neighbouring `Option` fields (`use_tls`, `tls_server_name`) omit it and deserialize fine when the key is absent.

### 2. `src/backend.rs` — resolve the effective token once, centrally

All six credential-carrying `BackendTrait` methods (`find`, `retrieve`, `store`, `list_sop_classes`, `store_batch`, `delete`) already take `token: Option<&str>` and dispatch per backend arm, and both gateway arms already hold their config (`Backend::DicomWeb { config: Arc<DicomWebConfig>, .. }`, `Backend::Dimse { config: Arc<DimseClientConfig>, .. }`). Add one helper:

```rust
impl Backend {
    /// The client's own credential wins; the configured token is the fallback
    /// for clients that presented none.
    fn effective_token<'a>(&'a self, client_token: Option<&'a str>) -> Option<&'a str> {
        match self {
            Backend::DicomWeb { config, .. } => client_token.or(config.auth_token.as_deref()),
            Backend::Dimse { config, .. }    => client_token.or(config.auth_token.as_deref()),
            _ => client_token,
        }
    }
}
```

Then add `let token = self.effective_token(token);` as the first line of each of those six methods (~lines 172, 188, 204, 217, 231, 248). Some arms currently destructure as `Backend::DicomWeb { qido, .. }` and will need `config` bound — that is the only other change. Doing it here rather than in the frontends means both the DIMSE SCP and DICOMWeb HTTP frontends are covered by one change.

**No changes are needed in the outbound client layers.** `wado.rs` / `qido.rs` / `stow.rs` already attach `Authorization: Bearer {tok}` whenever the token is `Some`, and `establish_association*()` already calls `.jwt(tok)` whenever it is `Some`. They simply start receiving `Some` where they previously got `None`.

### 3. `src/backend/dicomweb.rs` and `src/backend/dimse.rs` — echo

`echo(&self)` takes no token, but both helpers already receive their config (`dicomweb::echo(config, http)`, `dimse::echo(config, semaphore)`), so each can read `config.auth_token` directly and attach it. This matters more than it looks: `echo` is how an operator verifies the connection works, so an unauthenticated echo against an authenticated backend would fail and give a misleading "backend unreachable" signal.

### 4. `src/push.rs` — deliberately unchanged

SEND-RS retrieves from the configured backend via `backend.retrieve(&scope, token)`, which routes through `BackendTrait` and therefore picks up injection automatically. It then pushes to a **third-party destination** given per-request as `destination=URL`, using its own `StowClient` (`client.store_instance(&data, token)`). That destination is not the configured backend, so it must keep using the client-presented token. Leave that call site alone — add a brief comment so it is not "fixed" later.

### 5. Config GUI

- `models.rs`: add `pub auth_token: String` to `DicomWebBackendEdit` (~line 75) and `DimseClientEdit` (~line 104).
- `components.rs`: add a row to `show_dw_backend` (~line 63) and `show_dimse_client` (~line 227). Mask it with `.password(true)`, matching how the FHIR `client_secret` field is rendered.
- `app.rs`: map the field in `reload()` and write it in `save()`, omitting the key entirely when the field is blank (same pattern as the other optional string keys).
- `echo.rs`: include the token in `dicomweb_echo_from_edit` (~line 210) and `dimse_echo_from_edit` (~line 20). Without this the GUI's Echo button cannot verify a configured token, which is precisely what an operator needs to check after entering one.

Note this also partly answers a side effect of plan-16: in gateway mode the GUI no longer shows any Authentication section, and this field gives that mode its own, correctly-scoped credential input.

### 6. Documentation

- `doc/manual/04_authentication.md` — add a subsection under "Gateway mode" covering injection: what it is for (clients that cannot authenticate themselves), the relay-if-client-sent-one-else-inject rule, and the two config keys.
- `doc/manual/03_configuration_reference.md` — add `auth_token` to the `[dicomweb]` and `[dimse_client]` key tables.
- `doc/dcs/08_security.md` — §8.5.1 (outbound User Identity is now also sent when the client presented nothing but a token is configured) and §8.8 (the forwarding rule is no longer purely "what the client presented"). Add a limitation bullet: the token is stored in plaintext in `config.toml`, like `secret_key` and the OAuth `client_secret`.
- `README.md` — one sentence in the Authentication section.

---

## What stays the same

- Archive backend: unaffected; nothing is forwarded and `auth_token` is meaningless there.
- Frontend behaviour: unchanged from plan-16 — gateway mode still validates nothing and rejects no one.
- `src/auth.rs`, `[auth]`, `GatewayAccessControl`, `require_auth`: untouched.
- The outbound DICOMWeb and DIMSE SCU client layers: untouched (see step 2).

---

## Verification

- `cargo build --all-targets` and `cargo test`.
- Add unit coverage for `effective_token`: client-presented token wins over a configured one; configured token used when the client presented none; client token used when none is configured; `None` when neither exists; archive arm always passes the client token through.
- **The driving use case, end to end:** configure a DICOMWeb backend with `auth_token` and point a DIMSE SCU that sends no User Identity item at the DIMSE SCP frontend. Issue a C-FIND and confirm the outbound QIDO-RS request carries `Authorization: Bearer <configured token>` (mock HTTP backend or request logging).
- **Client token takes precedence:** repeat with a client that *does* present a JWT User Identity, and confirm the outbound request carries the *client's* token, not the configured one — the configured token must not mask a client that can authenticate for itself.
- **Relay with no fallback configured:** clear `auth_token`, repeat with a token-presenting client, and confirm the client's token is still relayed (plan-16 behaviour intact), and that a client presenting nothing results in no credential being sent.
- **DIMSE SCU backend:** configure `[dimse_client] auth_token`, drive it from the DICOMWeb HTTP frontend with no Authorization header, and confirm the outbound A-ASSOCIATE-RQ carries a User Identity sub-item (type 5) with the configured token.
- **Echo:** with a token configured, confirm the Config GUI Echo button succeeds against a backend that requires authentication, and that clearing the token makes it fail.
- **SEND-RS:** confirm a send-request still forwards the *client's* token to the third-party `destination` URL while using the configured token to retrieve from the backend.
