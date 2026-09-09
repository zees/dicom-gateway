# Plan: Split JWT Auth — Real Access Control in Archive Mode, Transparent Relay in Gateway Mode

## Supersedes plan-03

[plan-03-jwt-auth.md](plan-03-jwt-auth.md) designed `[auth]` as a single, uniform gate with no distinction between archive-backend and gateway-backend semantics, and made two explicit decisions this plan reverses for gateway mode:

- plan-03 line 10: *"When `[auth]` is configured, missing JWT = reject (no fallback to IP/AET allowlist)"* — applied identically regardless of `backend.mode`.
- plan-03 lines 197/561: *"Forwarding is only active when `[auth]` is configured. When auth is disabled, no token is forwarded in either direction."*

This plan keeps both rules for archive mode but drops them for gateway mode: forwarding becomes unconditional there, independent of whether `[auth]` exists at all (see Context below). Note the current implementation already deviates from plan-03's own forwarding rule for DIMSE specifically — `extract_jwt_from_assoc` forwards a client-presented JWT even when `[auth]` is absent, while `GatewayAccessControl` (correctly, per plan-03) skips validation in that case. The DICOMWeb HTTP side matches plan-03's original rule exactly. This plan resolves that split by making unconditional forwarding the deliberate, documented behavior for gateway mode on both frontends, rather than an accident on one of them.

## Context

`[auth]` (secret key + client list) is currently read the same way regardless of `backend.mode`:

- **Archive backend**: the frontend validates the presented token against `auth.clients` and rejects unrecognized ones. This is real access control — makes sense, since the archive *is* the resource being protected.
- **Gateway backends** (`dicom_web` / `dimse`): the frontend *also* validates against the same local client list, and only if that passes does it forward the token to the real backend (PACS / DICOMWeb archive). This double-checks against a list that has no relationship to the actual resource owner's identity store — the gateway isn't the authority on who's allowed to use the backend PACS, the backend PACS is. Requiring the token to *also* appear in the gateway's own `auth.clients` for a mode whose entire job is to relay credentials elsewhere doesn't reflect any real trust boundary, and is what caused the confusion this plan addresses.

There's also an existing inconsistency between frontends: the DIMSE SCP already extracts and forwards a client-presented JWT unconditionally (`extract_jwt_from_assoc` in [handler.rs](../dimse/scp/handler.rs) doesn't consult `config.auth` at all — only `GatewayAccessControl::check_access` does, at the association-negotiation gate). The DICOMWeb HTTP frontend's `require_auth` middleware ([auth.rs](../dicomweb/server/auth.rs)), by contrast, forwards nothing unless `[auth]` is configured. This plan also removes that inconsistency.

**Target behavior** (design decisions confirmed with the user):

- Archive mode: `[auth]` continues to work exactly as today — real access control, 401/association-reject on missing or unrecognized token, nothing forwarded (archive doesn't forward regardless).
- Gateway mode (`dicom_web` or `dimse` backend): no validation against `auth.clients` at all. Whatever credential the client presents (Bearer header / DIMSE User Identity `IdentityType=5`) is relayed to the backend **unconditionally** — even if `[auth]` isn't configured, even if the token doesn't match any local client. If `[auth]` happens to be present in `config.toml` while in gateway mode, it's simply inert — no warning, no error (silently ignored).
- Config GUI: the entire "Authentication" section is hidden when backend mode isn't Archive, so there's nothing that looks like an access-control list to configure in gateway mode. The underlying `[auth]` data (if any) is preserved in the edit buffer and round-trips on save even while hidden, so switching back to archive mode doesn't lose it.

---

## Implementation

### 1. `src/dimse/scp/handler.rs` — gate `GatewayAccessControl` construction on backend mode

At the two `GatewayAccessControl::new(...)` call sites (`handle_connection`, ~line 79), only pass `config.auth` through when `config.backend.mode == BackendMode::Archive`:

```rust
let access_ctrl = GatewayAccessControl::new(
    (config.backend.mode == BackendMode::Archive)
        .then(|| config.auth.as_ref().map(|a| Arc::new(a.clone())))
        .flatten()
);
```

`GatewayAccessControl` itself needs **no changes** — when constructed with `None`, `check_access` already returns `Ok(())` unconditionally (today's "auth disabled" path), which is exactly gateway-mode's "accept and don't check" behavior. `extract_jwt_from_assoc` also needs no changes — it already extracts whatever JWT is present in the association regardless of `config.auth`, so forwarding into `run_association`/the backend call already works correctly for gateway mode as-is.

### 2. `src/app_state.rs` — add `enforce_auth` to `AppState`

Add a field, mirroring the existing `allow_delete` pattern:

```rust
pub enforce_auth: bool,
```

with a `with_enforce_auth(mut self, enforce: bool) -> Self` builder alongside `with_allow_delete`.

### 3. `src/dicomweb/server/auth.rs` — mode-aware `require_auth`

Rewrite the middleware to branch on `state.enforce_auth`:

- `enforce_auth == true` (archive mode): keep today's behavior exactly — if `state.auth` is `Some`, require and validate a Bearer token (401 on missing/invalid); if `state.auth` is `None`, accept everything, insert `None::<AuthToken>`.
- `enforce_auth == false` (gateway mode): never reject. Extract the Bearer token if present (regardless of `state.auth`) and insert `Some(AuthToken(token))`; if absent, insert `None`. No call to `auth::validate_token` at all in this branch.

### 4. `src/main.rs` — wire `enforce_auth` through and fix the TUI status flag

- At both `AppState::new(...)` call sites (`FrontendMode::DicomWeb` branch ~line 337, and `FrontendMode::Both` branch ~line 375), add `.with_enforce_auth(...)`. For `DicomWeb`, compute `config.backend.mode == BackendMode::Archive` (same expression already used for `allow_delete` at line 334). For `Both`, backend is always the local archive, so pass `true` unconditionally.
- Fix `GatewayConfig.auth_enabled` (~line 612), currently `config.auth.is_some()`, which feeds the TUI's " JWT" status label ([tui/render.rs:316](../tui/render.rs)). Change to `config.auth.is_some() && config.backend.mode == BackendMode::Archive` so the tray/TUI stops claiming JWT auth is active when it isn't actually enforced.

### 5. `src/bin/config_gui/render.rs` — hide the Authentication section in gateway mode

Wrap the existing "Authentication" heading + `show_auth_panel(...)` block (~line 591-600) in `if self.backend.mode == 0 { ... }` (0 == Archive, matching the existing `BACKEND_MODES` index convention already used elsewhere in this file, e.g. line 420). No changes needed to load (`app.rs` ~line 296) or save (`app.rs` ~line 570) logic — those already run unconditionally, so a client list entered while in archive mode survives a switch to gateway mode and back.

### 6. `doc/manual/04_authentication.md` — rewrite around the archive/gateway split

Restructure the doc to lead with the distinction instead of documenting `[auth]` as one flat mechanism:

- **Archive mode** section: current "validate against `auth.clients`, reject on mismatch" behavior — unchanged, keep the existing config reference table and GUI walkthrough.
- **Gateway mode** section: explain that the gateway performs *no* credential checking of its own here — it is a transparent relay. A client's Bearer header or DIMSE User Identity is forwarded byte-for-byte to the backend target; the backend (real PACS / DICOMWeb archive) is solely responsible for deciding whether to trust it. State explicitly that `[auth]` has no effect in this mode and the Config GUI won't show it.
- Update the top-level delivery/forwarding tables (lines 3-18) to note the archive-vs-gateway split inline rather than implying uniform behavior.

### 7. `doc/dcs/08_security.md` and `doc/openapi.yaml` — correct the stale auth claims

plan-03 also wrote its "one uniform gate" model into the conformance statement and the API spec, so both contain statements that this change falsifies. Both must be corrected in the same commit — `08_security.md` is a customer-facing DICOM Conformance Statement, so leaving it contradicting the code is worse than a stale manual page.

`doc/dcs/08_security.md` — sections needing the archive/gateway split: **8.1** (intro claim that `[auth]` covers both frontends), **8.4.1** (inbound User Identity required/validated whenever `[auth]` is present), **8.5.1** (outbound forwarding gated on `[auth]`), **8.5.2** (association acceptance), **8.6** (HTTP Bearer enforced whenever `[auth]` is configured), **8.7.2** (scope the JWT sentence to archive mode), and **8.8** (the section intro, the "after successful validation" lead-in to the forwarding table, and the explicit "Forwarding is only active when `[auth]` is configured" sentence — the direct contradiction). Add a limitation bullet noting that gateway mode performs no client authentication at all.

`doc/openapi.yaml` — the `BearerAuth` security scheme description (enforcement is archive-mode-only; relaying is unconditional and unvalidated) and the `Unauthorized` response description (401 only occurs in archive mode).

---

## What stays the same

- `AuthConfig` / `ClientAuthConfig` schema in `config.rs` — unchanged.
- Token generation/hashing (`generate_secret_key`, `generate_token`, `hash_token`, `validate_token`) in `src/auth.rs` — unchanged, still used for archive-mode validation.
- `GatewayAccessControl` (`src/dimse/auth.rs`) — unchanged; reused via the `None`-when-not-archive call pattern.
- `extract_jwt_from_assoc` — unchanged; already unconditional.

---

## Verification

- `cargo build` and `cargo test` (existing unit tests in `src/auth.rs` cover token validation logic directly and are unaffected).
- Manual check, gateway mode: configure `backend.mode = "dicom_web"` with a `[frontend.dicomweb]` HTTP frontend and, optionally, a stale `[auth]` block. Confirm a request with **no** Authorization header succeeds (reaches the backend call), and a request with an arbitrary/unregistered Bearer token also succeeds *and* that exact header value shows up on the outbound WADO/QIDO/STOW request (e.g. via a local mock HTTP backend or logging).
- Manual check, gateway mode DIMSE: same idea — an association presenting an unregistered JWT User Identity should be accepted and the token relayed into the outbound C-STORE/C-FIND/C-GET association's own User Identity sub-item.
- Manual check, archive mode: confirm behavior is byte-for-byte unchanged — missing/invalid token still rejected (401 / association reject) when `[auth]` is configured; open access when `[auth]` is absent.
- Config GUI: open a config with `backend.mode = "archive"` and an existing `[auth]` client list — Authentication section visible, editable. Switch backend mode to DICOMWeb or DIMSE in the dropdown — Authentication section disappears. Switch back to Archive — client list is still there, unchanged. Save while in gateway mode and inspect `config.toml` — `[auth]` block (if it existed) is preserved as-is (dormant, not stripped).
