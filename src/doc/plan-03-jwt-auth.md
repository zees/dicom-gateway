# Plan: JWT-Based Client Authentication

## Context

The archive backend currently has no authentication on the DICOMWeb HTTP frontend and only an IP/AET allowlist for DIMSE. The goal is a test-grade JWT-based auth layer where the config GUI issues per-client tokens, only their SHA-256 hash is stored, and both HTTP Bearer and DIMSE PS3.7 D.3.3.7 delivery paths are supported.

Design decisions confirmed:
- No token expiry
- Hash-only lookup (no AET matching against `sub` claim)
- When `[auth]` is configured, missing JWT = reject (no fallback to IP/AET allowlist)

---

## Architecture

```
[auth]
secret_key = "<hex-32-bytes>"       # used only at token generation time

[[auth.clients]]
ae_title = "MY_SCANNER"
description = "Room 3"
token_hash = "<sha256-hex>"         # SHA-256(full_jwt_string), never plaintext
```

Validation path: hash the presented token → look up in `clients[]` → accept or reject. The secret key is **not** needed at runtime (no signature re-verification), so it need not live in `AppState`.

---

## Files to Create

| File | Purpose |
|------|---------|
| `src/auth.rs` | Token generation, hashing, validation |
| `src/dicomweb/server/auth.rs` | Axum Bearer-token middleware + `AuthToken` extension type |
| `src/dimse/auth.rs` | `GatewayAccessControl` implementing `AccessControl` trait |

## Files to Modify

| File | Change |
|------|--------|
| `Cargo.toml` | Add `jsonwebtoken`, `sha2`, `hex`, `rand` |
| `src/config.rs` | Add `ClientAuthConfig`, `AuthConfig`, `auth: Option<AuthConfig>` to `Config` |
| `src/lib.rs` | `pub mod auth;` |
| `src/app_state.rs` | Add `auth: Option<Arc<AuthConfig>>` field |
| `src/main.rs` | Pass `config.auth.clone()` to all `AppState::new()` call sites |
| `src/dicomweb/server/mod.rs` | `pub mod auth;`, add `require_auth` layer to `dicomweb_routes` |
| `src/dimse/mod.rs` | `pub mod auth;` |
| `src/dimse/scp/handler.rs` | Wire `GatewayAccessControl`, extract JWT from association, thread token through handlers |
| `src/dimse/scu/client.rs` | Add `token: Option<&str>` to all 9 `establish_association*` functions |
| `src/dicomweb/client/qido.rs` | Add `token` parameter, add `Authorization` header to reqwest calls |
| `src/dicomweb/client/wado.rs` | Same |
| `src/dicomweb/client/stow.rs` | Same |
| `src/backend.rs` | Add `token: Option<&str>` to `find()`, `retrieve()`, `store()` |
| `src/dicomweb/server/qido/handlers.rs` | Extract `AuthToken` extension, pass to backend |
| `src/dicomweb/server/wado/handlers.rs` | Same |
| `src/dicomweb/server/stow/handlers.rs` | Same |
| `src/bin/config_gui/models.rs` | Add `ClientAuthEdit`, `AuthEdit`, `TokenDialogState`; extend `ConfigApp` |
| `src/bin/config_gui/components.rs` | Add `show_auth_panel()` |
| `src/bin/config_gui/dialogs.rs` | Add `show_token_dialog()` |
| `src/bin/config_gui/app.rs` | `reload()` / `save()` round-trip for auth; token generation flow |
| `src/bin/config_gui/render.rs` | Add Authentication section below backend config |
| `dicom-ul-patched/src/association/server.rs` | Add `user_identity()` getter to `ServerAssociation` |

---

## Step-by-Step Implementation

### 1. Cargo.toml — new deps
```toml
jsonwebtoken = "9"
sha2 = "0.10"
hex = "0.4"
rand = "0.8"
```

### 2. `src/config.rs` — new types

```rust
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ClientAuthConfig {
    pub ae_title: String,
    #[serde(default)]
    pub description: String,
    pub token_hash: String,   // hex(SHA-256(jwt_string))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AuthConfig {
    pub secret_key: String,   // 64 hex chars = 32 bytes
    #[serde(default)]
    pub clients: Vec<ClientAuthConfig>,
}
```

Add to `Config`: `pub auth: Option<AuthConfig>`

### 3. `src/auth.rs` — core logic

```rust
pub struct GatewayClaims { pub sub: String, pub iat: u64 }

pub fn generate_secret_key() -> String               // 32 random bytes → hex
pub fn generate_token(secret_key_hex: &str, ae_title: &str) -> anyhow::Result<String>
pub fn hash_token(token: &str) -> String             // hex(SHA-256(token))
pub fn validate_token(auth: &AuthConfig, token: &str) -> Result<String, AuthError>
// validate_token: hash the token, search clients for matching token_hash, return ae_title

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("missing token")] Missing,
    #[error("unauthorized")]  Unauthorized,
}
```

`validate_token` does NOT re-verify the JWT signature — hash lookup only.

### 4. `src/app_state.rs`

Add field: `pub auth: Option<Arc<AuthConfig>>`
Update `new()` signature to accept `auth: Option<AuthConfig>` and wrap in `Arc`.

### 5. `src/main.rs`

All three `AppState::new()` call sites get `config.auth.clone()` as third argument.

### 6. `src/dicomweb/server/auth.rs` — Axum middleware

```rust
pub async fn require_auth(
    State(state): State<Arc<AppState>>,
    request: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode>
```

- If `state.auth` is `None` → pass through.
- Extract `Authorization: Bearer <token>` → `StatusCode::UNAUTHORIZED` if missing/invalid.
- Call `auth::validate_token(auth_cfg, token)` → `401` on error.

Wire-up in `build_router` in `src/dicomweb/server/mod.rs`:
```rust
let dicomweb_routes = dicomweb_routes
    .layer(middleware::from_fn_with_state(Arc::clone(&state), require_auth));
```
This goes **before** the `.nest()` call, protecting the DICOMWeb routes only.
Top-level `/health` remains unauthenticated.

### 7. `src/dimse/auth.rs` — DIMSE access control

```rust
pub struct GatewayAccessControl { auth: Option<Arc<AuthConfig>> }

impl GatewayAccessControl {
    pub fn new(auth: Option<Arc<AuthConfig>>) -> Self { ... }
}

impl AccessControl for GatewayAccessControl {
    fn check_access(&self, _, _, _, user_identity: Option<&UserIdentity>)
        -> Result<(), AssociationRJServiceUserReason>
    {
        let Some(auth_cfg) = self.auth.as_deref() else { return Ok(()); };

        let identity = user_identity
            .ok_or(AssociationRJServiceUserReason::NoReasonGiven)?;

        if identity.identity_type() != UserIdentityType::Jwt {
            return Err(AssociationRJServiceUserReason::NoReasonGiven);
        }

        let token = std::str::from_utf8(identity.primary_field())
            .map_err(|_| AssociationRJServiceUserReason::NoReasonGiven)?;

        auth::validate_token(auth_cfg, token)
            .map(|_| ())
            .map_err(|_| AssociationRJServiceUserReason::NoReasonGiven)
    }
}
```

Wire-up in `src/dimse/scp/handler.rs` `handle_connection()`:
```rust
let access_ctrl = GatewayAccessControl::new(
    config.auth.as_ref().map(|a| Arc::new(a.clone()))
);
let mut opts = ServerAssociationOptions::new()
    .ae_access_control(access_ctrl)
    .ae_title(...) // rest unchanged
```

Note: `ae_access_control()` is a consuming builder that changes the type parameter — call it first before the other builder methods.

---

## Token Forwarding

Forwarding is **only active when `[auth]` is configured** (i.e. the gateway validated the token). When auth is disabled, no token is forwarded in either direction.

### Direction 1: DIMSE → DICOMWeb backend

```
Inbound A-ASSOCIATE-RQ (JWT in UserIdentity type 5)
  → validated by GatewayAccessControl (step 7)
  → association established
  → JWT extracted from assoc.user_identity()
  → threaded through run_association() → handle_cfind/cget/cmove/cstore()
  → backend.find/retrieve/store(…, Some(token))
  → Backend::DicomWeb adds Authorization: Bearer <token> to reqwest request
```

### Direction 2: HTTP → DIMSE backend

```
Inbound HTTP request (Authorization: Bearer <token>)
  → validated by require_auth middleware (step 6)
  → AuthToken extension inserted into request
  → handler extracts Extension<Option<AuthToken>>
  → backend.find/retrieve/store(…, token.as_deref())
  → Backend::Dimse calls establish_association*(cfg, token)
  → ClientAssociationOptions::new().jwt(token).establish(addr)
  → A-ASSOCIATE-RQ sent to PACS with UserIdentity type 5
```

### Step A: `dicom-ul-patched/src/association/server.rs` — add getter

`ServerAssociation` stores `user_variables: Vec<UserVariableItem>` but has no public getter for the identity. Add to the `impl<S> ServerAssociation<S>` block:

```rust
pub fn user_identity(&self) -> Option<&UserIdentity> {
    self.user_variables.iter().find_map(|v| match v {
        UserVariableItem::UserIdentityItem(id) => Some(id),
        _ => None,
    })
}
```

Note: `ClientAssociationOptions` **already has `.jwt(T)`** builder (line 482 of client.rs) — no library changes needed on the outbound side.

### Step B: `src/backend.rs` — add token parameter

Add `token: Option<&str>` as the last parameter to `find()`, `retrieve()`, and `store()` on the `Backend` enum. Each arm handles it:

- **`Backend::DicomWeb`**: passes `token` to the respective client method
- **`Backend::Dimse`**: passes `token` to `establish_association*(cfg, token)`
- **`Backend::LocalArchive`**: ignores `token` (no forwarding for local archive)
- **`Backend::Test`**: ignores `token`

### Step C: `src/dimse/scu/client.rs` — JWT in outbound associations

All 9 `establish_association*()` functions get `token: Option<&str>` as a new parameter. Each adds the jwt to the builder when present:

```rust
pub fn establish_association(cfg: &DimseClientConfig, token: Option<&str>)
    -> Result<ClientAssociation<TcpStream>>
{
    let mut opts = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        // ... existing presentation contexts ...
        ;

    if let Some(tok) = token {
        opts = opts.jwt(tok);
    }

    opts.establish(addr)
}
```

Same pattern for all TLS variants (`establish_association_tls`, `establish_association_cget_tls`, etc.).

### Step D: `src/dicomweb/client/qido.rs`, `wado.rs`, `stow.rs` — Bearer header

Add `token: Option<&str>` to each public query/retrieve/store method. When `Some`, add the header to the reqwest builder:

```rust
pub async fn query_studies(&self, params: &FindQuery, token: Option<&str>)
    -> Result<Vec<InMemDicomObject>>
{
    let mut req = self.client
        .get(&url)
        .header(reqwest::header::ACCEPT, "application/dicom+json");

    if let Some(tok) = token {
        req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {tok}"));
    }

    // ... existing response handling unchanged ...
}
```

### Step E: `src/dicomweb/server/auth.rs` — insert `AuthToken` extension

Update the existing `require_auth` middleware. After successful `validate_token`, insert the raw token string into request extensions so downstream handlers can forward it:

```rust
#[derive(Clone)]
pub struct AuthToken(pub String);

// In require_auth, after validation:
let token_str = token.to_string();
auth::validate_token(auth_cfg, &token_str)
    .map_err(|_| StatusCode::UNAUTHORIZED)?;

// Insert for downstream handlers:
request.extensions_mut().insert(Some(AuthToken(token_str)));
next.run(request).await

// When auth is disabled (pass-through path):
request.extensions_mut().insert(None::<AuthToken>);
next.run(request).await
```

### Step F: HTTP handlers (`qido/`, `wado/`, `stow/`)

Each handler receives the extension and passes it to the backend:

```rust
pub async fn search_studies(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Option<AuthToken>>,
    Query(params): Query<...>,
) -> Response {
    let token = auth.as_ref().map(|t| t.0.as_str());
    match state.backend.find(&query, token).await { ... }
}
```

### Step G: `src/dimse/scp/handler.rs` — extract and thread JWT

After the association is established (both TLS and plain branches), extract the JWT before calling `run_association()`:

```rust
// After: let assoc = tokio::task::block_in_place(|| opts.establish(socket)...)?;
let jwt_token: Option<String> = assoc.user_identity()
    .filter(|id| id.identity_type() == UserIdentityType::Jwt)
    .and_then(|id| std::str::from_utf8(&id.primary_field()).ok())
    .map(String::from);

run_association(assoc, peer, peer_ip, config, backend, guard, jwt_token).await
```

`run_association()` gains a `token: Option<String>` parameter and passes it to each `handle_cfind/cget/cmove/cstore()` call, which in turn passes `token.as_deref()` to `backend.find/retrieve/store()`.

---

### 8. Config GUI — models (`src/bin/config_gui/models.rs`)

```rust
#[derive(Default, Clone)]
pub struct ClientAuthEdit {
    pub ae_title: String,
    pub description: String,
    pub token_hash: String,
    pub pending_token: Option<String>,  // transient, never saved
}

#[derive(Default)]
pub struct AuthEdit {
    pub enabled: bool,
    pub secret_key: String,
    pub clients: Vec<ClientAuthEdit>,
}

pub struct TokenDialogState {
    pub ae_title: String,
    pub token: String,
}
```

Add to `ConfigApp`:
```rust
pub auth: AuthEdit,
pub token_dialog: Option<TokenDialogState>,
```

### 9. Config GUI — component (`src/bin/config_gui/components.rs`)

`show_auth_panel(ui: &mut egui::Ui, auth: &mut AuthEdit) -> Option<(usize, String)>`

Renders:
- Checkbox: "Enable JWT authentication"
- When enabled:
  - Read-only `secret_key` field + "Regenerate key" button (with warning that all existing tokens become invalid)
  - Client list: each row shows ae_title, description (editable), masked hash (`sha256:…`), "Generate token" button, "✕ Remove" button
  - "+ Add client" button
- Returns `Some((index, token))` when "Generate token" is clicked

### 10. Config GUI — dialog (`src/bin/config_gui/dialogs.rs`)

`impl ConfigApp { fn show_token_dialog(&mut self, ctx: &egui::Context) }`

- Opens a non-collapsible `egui::Window` when `self.token_dialog.is_some()`
- Monospace read-only text showing the full JWT
- "Copy to clipboard" button
- Warning label: "This token will not be shown again. Save your config to persist the hash."
- "Close" button → `self.token_dialog = None`

### 11. Config GUI — app logic (`src/bin/config_gui/app.rs`)

**`reload()`**: Map `config.auth` → `AuthEdit`.

**`save()`** (TOML serialization via `toml_edit`):
- If `auth.enabled` and `auth.secret_key.is_empty()` → auto-generate via `auth::generate_secret_key()`
- Write `[auth]` table with `secret_key` and `[[auth.clients]]` array-of-tables
- If not enabled → `doc.remove("auth")`

**Token generation flow** (triggered from panel returning `Some((idx, token))`):
1. `hash = auth::hash_token(&token)`
2. `self.auth.clients[idx].token_hash = hash`
3. `self.token_dialog = Some(TokenDialogState { ae_title, token })`
4. Do NOT auto-save — user must click "Save"

### 12. Config GUI — render (`src/bin/config_gui/render.rs`)

Add after existing backend sections:
```rust
ui.separator();
ui.heading("Authentication");
if let Some((idx, token)) = show_auth_panel(ui, &mut self.auth) {
    let ae = self.auth.clients[idx].ae_title.clone();
    let hash = dicom_gateway::auth::hash_token(&token);
    self.auth.clients[idx].token_hash = hash;
    self.token_dialog = Some(TokenDialogState { ae_title: ae, token });
}
// ...
self.show_token_dialog(&ctx);  // at bottom of ui()
```

---

## Documentation Changes

### 13. `doc/openapi.yaml`

**Add `components/securitySchemes`:**
```yaml
securitySchemes:
  BearerAuth:
    type: http
    scheme: bearer
    bearerFormat: JWT
    description: >
      JWT issued by the dicom-gateway-config GUI. Only enforced when the
      `[auth]` section is present in the gateway configuration. When auth
      is not configured, all requests are accepted without a token.
      When a DIMSE backend is active, the validated token is transparently
      forwarded to the backend as a PS3.7 User Identity Negotiation sub-item
      (IdentityType = 5, JWT).
```

**Add `components/responses/Unauthorized`:**
```yaml
Unauthorized:
  description: Missing or invalid Bearer token (only returned when [auth] is configured)
  content:
    application/json:
      schema:
        type: object
        properties:
          error:
            type: string
```

**Add global security** (after `tags:`, before `paths:`):
```yaml
security:
  - BearerAuth: []
```

This applies `BearerAuth` to all endpoints by default. The top-level `/health`
(full URL `/health`, outside the `/dicomweb` mount, not documented here) is
always unprotected and used for load-balancer checks. The documented `/health`
endpoint (at `/dicomweb/health`) falls under the global security requirement
when auth is enabled.

**Add `"401": $ref: "#/components/responses/Unauthorized"` to every non-OPTIONS
operation** (all `get:` and `post:` blocks under `/studies`, `/studies/{…}/series`,
`/studies/{…}`, `/studies/{…}/series/{…}`, `/studies/{…}/series/{…}/instances`,
`/studies/{…}/series/{…}/instances/{…}`, and `/health`).

**Update `info/description`** to note that auth is optional and configurable.

---

### 14. `doc/dcs/08_security.md`

**8.1 Introduction** — replace last sentence:

> *Before:* "Authentication is limited to certificate-based mutual TLS (mTLS); no username/password or token-based authentication is implemented."
>
> *After:* "Authentication is limited to certificate-based mutual TLS (mTLS) by default. Optionally, JWT Bearer token authentication can be enabled via the `[auth]` configuration section, covering both the DICOMWeb HTTP frontend and the DIMSE SCP frontend."

**8.4.1 Secure Use and User Identity Profiles** — replace entire paragraph:

> *Before:* "User Identity Negotiation (PS3.7 Annex D) is not implemented. The gateway accepts any calling AE title (subject to optional allowlist filtering in archive mode)."
>
> *After:* "User Identity Negotiation (PS3.7 Annex D.3.3.7) is supported on both inbound and outbound DIMSE associations when the optional `[auth]` configuration section is present. On inbound associations, the gateway requires `IdentityType = 5 (JWT)` in the User Identity sub-item; associations presenting no User Identity item or an unsupported identity type are rejected with A-ASSOCIATE-RJ (Service User, No Reason Given). On outbound associations to a DIMSE backend, the gateway forwards the validated JWT as a User Identity sub-item (type 5) in the A-ASSOCIATE-RQ. When `[auth]` is absent, inbound User Identity sub-items are silently ignored and outbound associations carry no User Identity sub-item."

**8.5.1 Association Initiation** — replace:

> *Before:* "User identity negotiation is not performed on outbound associations."
>
> *After:* "When `[auth]` is configured and the backend is a DIMSE SCP, the gateway includes a User Identity sub-item (`IdentityType = 5, JWT`) in the outbound A-ASSOCIATE-RQ. The JWT is the same token that was received on the inbound interface — either via `Authorization: Bearer` header (DICOMWeb frontend) or via an inbound DIMSE User Identity sub-item. When `[auth]` is absent, or the backend is not DIMSE, no User Identity sub-item is sent."

**8.5.2 Association Acceptance** — replace:

> *Before:* "User identity negotiation items in inbound A-ASSOCIATE-RQ are silently ignored."
>
> *After:* "When `[auth]` is configured: User Identity sub-items are required and validated. The JWT in the primary field is hashed (SHA-256) and compared against the registered client list. Invalid or absent tokens result in association rejection. When `[auth]` is absent: User Identity sub-items are silently ignored (backwards-compatible behavior)."

**8.6 Web Services Security Features** — replace last two bullet points about HTTP auth:

> *Before:* "HTTP authentication (Basic Auth, Bearer token, OAuth 2.0) is not implemented. If authentication is required, a reverse proxy (e.g., nginx) must be placed in front of the gateway."
>
> *After:* "HTTP Bearer token authentication is supported and enforced when `[auth]` is configured. All DICOMWeb endpoints require an `Authorization: Bearer <token>` header; requests without a valid token receive `401 Unauthorized`. The `/health` endpoint (top-level, outside the DICOMWeb mount path) is always exempt and suitable for load-balancer health checks. When `[auth]` is absent, all requests are accepted without authentication."

**8.7.2 Network Security** — add sentence at end of first bullet:

> "When JWT authentication is enabled via `[auth]`, a valid JWT is required regardless of source IP or AE title; the `allowed_callers` allowlist is no longer the primary access control gate."

**New section 8.8** — append at end of file:

```markdown
## 8.8 JWT Client Authentication

When the optional `[auth]` configuration section is present, both the DIMSE SCP
and DICOMWeb HTTP frontends enforce token-based authentication.

**Token issuance:** Tokens are HMAC-SHA256 signed JWTs (RFC 7519) generated by
the `dicom-gateway-config` GUI. Claims: `sub` (registered AE title label),
`iat` (issue timestamp). No expiry (`exp`) is set; tokens are valid indefinitely
until manually revoked.

**Token storage:** Only `hex(SHA-256(token_string))` is persisted in the TOML
config file. The plaintext token is displayed once at generation time and cannot
be recovered. A lost token must be regenerated, which invalidates the previous one.

**Validation:** The presented token string is hashed (SHA-256) and compared
against stored hashes. JWT signature is not re-verified at validation time;
the signing key is used only at issuance.

**Inbound delivery paths (client → gateway):**

| Interface | Mechanism |
|-----------|-----------|
| DICOMWeb HTTP | `Authorization: Bearer <token>` request header |
| DIMSE SCP | PS3.7 Annex D.3.3.7 User Identity Negotiation, `IdentityType = 5 (JWT)`, token UTF-8 encoded in the primary field |

**Token forwarding (gateway → backend):**

After successful validation, the gateway transparently forwards the token to the
backend using the native protocol of that backend:

| Inbound | Backend | Forwarding mechanism |
|---------|---------|----------------------|
| DICOMWeb HTTP Bearer | DIMSE SCP | A-ASSOCIATE-RQ User Identity sub-item, `IdentityType = 5 (JWT)` |
| DIMSE User Identity (JWT) | DICOMWeb HTTP | `Authorization: Bearer <token>` request header |
| Either | Local archive | No forwarding (local store, no remote auth) |

Forwarding is only active when `[auth]` is configured. When auth is disabled,
no token is propagated to the backend.

**Limitations (test implementation):**
- Tokens do not expire.
- No token blocklist; revocation requires editing the config file and restarting.
- The HMAC signing key is stored in the TOML config file in plaintext.
- JWT signature is not re-verified on each request.
- Calling AE title is not matched against the token's `sub` claim.
```

---

## Verification

1. **Unit tests in `src/auth.rs`**:
   - `generate_token` → `hash_token` → `validate_token` round-trip returns the ae_title
   - Wrong token returns `AuthError::Unauthorized`

2. **HTTP integration** (extend `start_test_server` in `src/dicomweb/server/mod.rs`):
   - Auth disabled: requests pass without `Authorization` header
   - Auth enabled, no header: `401`
   - Auth enabled, valid Bearer token: `200`
   - Auth enabled, wrong token: `401`

3. **DIMSE integration** (extend existing cecho test):
   - Auth disabled: association without UserIdentity accepted
   - Auth enabled, no UserIdentity: association rejected
   - Auth enabled, valid JWT in UserIdentity type 5: association accepted

4. **Token forwarding — HTTP → DIMSE** (extend DIMSE integration test):
   - Configure DIMSE backend; issue HTTP request with valid Bearer token
   - Capture the outbound A-ASSOCIATE-RQ; verify `UserIdentityItem` with type 5 and correct token bytes are present

5. **Token forwarding — DIMSE → DICOMWeb** (extend DICOMWeb backend test):
   - Configure DICOMWeb backend; send DIMSE association with valid JWT in UserIdentity
   - Capture the outbound HTTP request; verify `Authorization: Bearer <token>` header matches the presented JWT

6. **GUI smoke test**: Launch `dicom-gateway-config`, add a client, generate token, verify the dialog appears, close, save config, reload — confirm hash is preserved and plaintext token is gone.
