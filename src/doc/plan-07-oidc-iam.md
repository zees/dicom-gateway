# Plan: Migrate Auth to External IAM (any OIDC-compliant provider)

## Context

The current `src/auth.rs` implements a minimal self-contained IAM: tokens are
HMAC-SHA256 JWTs signed with a locally stored secret key, then validated by
comparing the SHA-256 hash of the presented token against pre-registered hashes.
This is sufficient for testing but puts the gateway in charge of key management
and client provisioning — responsibility that belongs to a real IAM.

The goal is to replace this with OIDC-compliant JWT validation against any
standards-compliant OIDC provider, so that:
- Tokens are issued and signed by the IAM, not the gateway.
- The gateway verifies the signature cryptographically, not by hash comparison.
- Client/user management moves entirely to the IAM.

---

## Compatible IAM Providers

Because the implementation is based purely on OIDC standards (discovery document
+ JWKS + JWT), it works with **any compliant provider**:

| Provider | Type | Notes |
|----------|------|-------|
| **Keycloak** | self-hosted, OSS | Reference implementation; full-featured |
| **Authentik** | self-hosted, OSS | Modern Python-based; lighter to run |
| **Dex** | self-hosted, OSS | CNCF project; minimal, good for k8s |
| **Zitadel** | self-hosted or SaaS, OSS | Cloud-native, good REST API |
| **Auth0** | SaaS | Commercial; widely used |
| **Microsoft Entra ID** | SaaS | Enterprise / Azure environments |
| **Google Identity** | SaaS | If Google Workspace is already in use |

The gateway only needs: an `issuer_url` that exposes
`/.well-known/openid-configuration`, standard RS256/ES256 signed JWTs, and an
`audience` claim. All providers above satisfy this.

## Approach: Local JWKS Verification (preferred over token introspection)

The provider signs JWTs with an asymmetric key (RS256 or ES256). The gateway
fetches the public keys once from the OIDC discovery document and caches them
with a short TTL. Each incoming token is verified locally — no per-request
round-trip to the IAM server. This is the standard pattern used by resource
servers in OAuth2.

Token introspection (calling the IAM on every request) is simpler to implement
but adds latency and a hard runtime dependency on the IAM being reachable for
every DICOM operation. JWKS caching avoids both.

---

## AE Title Extraction from Claims

The current system maps token → AE title via `ClientAuthConfig.token_hash`.
With an external IAM, the AE title (or equivalent caller identity) must come
from a JWT claim. Two options:

- **Custom claim** `ae_title` populated by an attribute mapper in the IAM —
  cleanest, preserves the existing `AuthToken` semantic downstream. All listed
  providers support custom claims.
- **`sub` claim** — always present, but may be a UUID (Keycloak, Authentik) or
  a username (Dex, Entra ID) depending on the provider. Less readable but
  requires no custom mapper configuration.

Recommended: configurable claim name (default `"sub"`), so operators can choose
per deployment.

---

## Files to Change

| File | Change |
|------|--------|
| `src/auth.rs` | Replace with OIDC JWT verifier: fetch/cache JWKS, verify RS256/ES256 signature, extract configured claim |
| `src/config.rs` | Replace `AuthConfig` + `ClientAuthConfig` with `OidcConfig` (issuer URL, audience, claim name) |
| `src/app_state.rs` | Replace `Option<Arc<AuthConfig>>` with `Option<Arc<OidcState>>` (config + cached JWKS + reqwest client) |
| `src/dicomweb/server/auth.rs` | Call new async `verify_token()` instead of sync `validate_token()`; propagate the extracted identity |
| `src/dimse/auth.rs` | Call new async `verify_token()`; `AccessControl::check_access` is sync — needs a blocking bridge |
| `src/bin/config_gui/` | Remove token-provisioning UI; add OIDC server URL, realm, audience, claim name fields |
| `Cargo.toml` | No new crates required: `jsonwebtoken` already supports JWKS (`DecodingKey::from_jwk`), `reqwest` already present |

---

## Detailed Steps

### 1. New config structure (`src/config.rs`)

Remove `AuthConfig` and `ClientAuthConfig`. Add:

```rust
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OidcConfig {
    /// OIDC issuer base URL, e.g. "https://keycloak.example.com/realms/myrealm"
    pub issuer_url: String,
    /// Expected `aud` claim value (the gateway's client_id in the IAM).
    pub audience: String,
    /// JWT claim whose value becomes the caller's identity (default: "sub").
    #[serde(default = "default_identity_claim")]
    pub identity_claim: String,
}
fn default_identity_claim() -> String { "sub".to_string() }
```

TOML section becomes:
```toml
[auth]
issuer_url = "https://keycloak.example.com/realms/myrealm"
audience   = "dicom-gateway"
identity_claim = "preferred_username"   # optional
```

### 2. New auth module (`src/auth.rs`)

Replace all current content with:

```rust
pub struct OidcState {
    config:     OidcConfig,
    jwks_cache: RwLock<Option<(JwkSet, Instant)>>,
    http:       reqwest::Client,
}

impl OidcState {
    pub fn new(config: OidcConfig, http: reqwest::Client) -> Self { ... }

    // Fetch JWKS URI from /.well-known/openid-configuration, cache for 5 min.
    async fn jwks(&self) -> Result<JwkSet> { ... }

    // Verify token: decode header → find matching JWK by kid → verify signature
    // → check iss/aud/exp → extract identity_claim.
    pub async fn verify_token(&self, token: &str) -> Result<String, AuthError> { ... }
}
```

`jsonwebtoken::decode` + `DecodingKey::from_jwk` handles RS256/ES256 without
additional crates. The `jsonwebtoken::Validation` struct checks `iss`, `aud`,
and `exp` automatically.

### 3. AppState (`src/app_state.rs`)

```rust
pub struct AppState {
    pub backend:  Arc<Backend>,
    pub gateway:   Arc<GatewayState>,
    pub oidc:     Option<Arc<OidcState>>,   // replaces `auth`
    pub send_requests: ...,
    pub send_request_ttl_secs: u64,
}
```

Construct `OidcState` once at startup with the shared `reqwest::Client`.

### 4. DICOMWeb middleware (`src/dicomweb/server/auth.rs`)

The middleware already extracts the Bearer token correctly. Change:

```rust
// before:
if auth::validate_token(auth_cfg, &token).is_err() { ... }

// after:
match oidc_state.verify_token(&token).await {
    Ok(identity) => { request.extensions_mut().insert(Some(AuthToken(identity))); }
    Err(_)       => return StatusCode::UNAUTHORIZED.into_response(),
}
```

`AuthToken` now carries the identity string (sub / preferred_username) instead
of the raw token. Downstream handlers that forward the token to backends will
need to re-present the raw Bearer string — keep both if needed, or change
`AuthToken` to `AuthToken { identity: String, raw_token: String }`.

### 5. DIMSE access control (`src/dimse/auth.rs`)

`AccessControl::check_access` is a sync trait from `dicom-ul`. Two options:

- **`block_on`**: Run `verify_token` on a new Tokio handle inside the sync
  method — acceptable if DIMSE associations are established infrequently.
- **Pre-validate**: Validate the token before handing the association to
  `dicom-ul`, keeping `AccessControl` as a no-op. More complex restructuring.

Recommended: `tokio::runtime::Handle::current().block_on(oidc.verify_token(token))`
inside `check_access` — straightforward, no restructuring required.

### 6. GUI (`src/bin/config_gui/`)

- Remove: secret key field, "Generate Key" button, client list with token hash
  display, token generation logic.
- Add: `issuer_url` text field, `audience` text field, `identity_claim` text
  field (with default hint). No token provisioning — that is the IAM's job.

### 7. Dependencies (`Cargo.toml`)

No new crates. Crates to possibly remove:
- `sha2`, `hex`, `rand` — only used by the old auth; remove if unused elsewhere.
- Keep `jsonwebtoken = "9"` (already used) — verify JWKS decoding is available
  (it is, via `jsonwebtoken::jwk::JwkSet` + `DecodingKey::from_jwk`).

---

## What to Keep from the Old System

- `AuthError` type — reuse with updated variants (`Missing`, `Unauthorized`,
  `IssuerUnreachable` for JWKS fetch failures).
- The `None`-means-disabled pattern in config and middleware — keep as-is.
- `AuthToken` extension type in axum — keep the concept, adjust the payload.

---

## Verification

Example using Keycloak (quickest to spin up locally):

1. `docker run -p 8080:8080 -e KC_BOOTSTRAP_ADMIN_USERNAME=admin -e KC_BOOTSTRAP_ADMIN_PASSWORD=admin quay.io/keycloak/keycloak start-dev`
2. Create realm, client (`dicom-gateway`, confidential), and a test user.
3. Obtain an access token via client-credentials or password grant.
4. Configure gateway: `issuer_url = "http://localhost:8080/realms/myrealm"`, `audience = "dicom-gateway"`.
5. `curl -H "Authorization: Bearer <token>" http://localhost:<gateway-port>/wado/...` → 200.
6. Present an expired or tampered token → 401.
7. Omit `[auth]` section in config → all requests pass without a token.
8. DIMSE: connect with JWT UserIdentity → association accepted; no identity → rejected.

The same test flow applies to any other provider — only step 1–3 differ.
