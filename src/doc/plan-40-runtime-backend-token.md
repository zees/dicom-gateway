# Plan 40 — Runtime update of the backend token

> *Status: **built 2026-10-20**, uncommitted. Unit and route tests pass; DICOMweb
> rotation verified live on a scratch instance (DIMSE frontend → mock backend).
> Deviations: the idle-pool purge releases associations keyed on the *retired
> token's value* (via `FallbackToken::on_replace`) instead of a fallback flag in
> `PoolKey`; there is no web-editor checkbox for `allow_token_api`, because the
> editor has no `[admin]` tab — it is a `config.toml` switch only. Not run: the
> DIMSE-backend rotation against a real PACS, and a client JWT relayed live.*

## Context

[Plan 17](plan-17-inject-backend-token.md) gave both gateway backends a
fallback credential: `auth_token` in `[dicomweb]` and `[dimse_client]`. The
gateway presents it to the backend whenever the client presented none: as
`Authorization: Bearer` for DICOMweb, and as a User Identity sub-item
(type 5) for the DIMSE SCU. A token the client presents always wins.

That token is read once from `config.toml` and lives in
`Arc<DicomWebConfig>` / `Arc<DimseClientConfig>` for the life of the process.
One gateway use case gets its token from an issuer that expires it on a short
schedule. Today the only way to replace it is to edit `config.toml`. The config
watcher then restarts the instance, which drops every open association,
transfer and admin session. The cache, the pools and the learned-class state
all start cold. Doing that every few minutes or hours is not acceptable.

This plan adds an **admin REST API that replaces the fallback token at
runtime**, with no restart. An external rotator (cron job, sidecar, the
issuer's own hook) can call it with `curl`.

### Design decisions

1. **Endpoint on the existing admin listener**, under `/api/backend/auth-token`.
   No new port. The admin listener already has its own bind address
   (loopback by default), TLS and optional mTLS (`[admin] require_client_cert`).
   All of these apply to the new endpoint unchanged, because they work at the
   listener and TLS layers.
2. **No additional authentication for now**, as requested. The endpoint is
   exempt from the session login and from the CSRF header, so a script can
   call it without a browser session. This can change later (see
   [Later](#later-not-in-this-plan)).
3. **Off unless switched on**: `[admin] allow_token_api = false` by default.
   This turns the feature on; it is not a security measure. Like
   `allow_config_write` and `allow_restart`, it means an instance that never
   asked for an unauthenticated write endpoint does not get one. *(Drop this
   switch if you'd rather have the endpoint always present when the admin UI
   is on.)*
4. **Kept in memory only, not written to `config.toml`.** Writing the file
   would trip the config watcher and restart the instance, which is exactly
   what this plan avoids. After a restart the gateway uses the `config.toml`
   value again until the rotator next pushes one. `GET` reports where the
   current token came from, so a rotator can see when that has happened (see
   step 3).
5. **The plan 17 rule is unchanged.** The runtime token only replaces the
   *fallback*. A client-presented token is still relayed in preference to it.
   SEND-RS destinations still receive only the client's token
   ([push.rs:197](../push.rs)).
6. **The token stays opaque.** The gateway does not verify it and does not
   need to understand it. If it happens to be a JWT, `GET` reports its `exp`
   claim (decoded, not verified) for the rotator's benefit. Nothing else
   depends on that.
7. **The token is never echoed back** through the API, the logs or the live
   feed. Only a short SHA-256 fingerprint is shown, so an operator can match
   a token against what they pushed.

---

## API

All bodies are JSON. The routes exist only when `allow_token_api = true`;
otherwise they answer `404`.

| Method & path | Body | Success | Meaning |
|---|---|---|---|
| `GET /api/backend/auth-token` | — | `200` status object | What the backend currently falls back to |
| `PUT /api/backend/auth-token` | `{"token": "<opaque>"}` | `200` status object | Replace the fallback token now |
| `DELETE /api/backend/auth-token` | — | `200` status object | Drop the runtime token and go back to the `config.toml` value (if any) |

Status object:

```json
{
  "backend": "dicomweb",
  "source": "runtime",
  "fingerprint": "3f9a1c0e7b22",
  "set_unix": 1792483200,
  "expires_unix": 1792486800
}
```

- `source`: `"runtime"` (set through this API), `"config"` (from
  `config.toml`) or `"none"` (no fallback token at all).
- `fingerprint`: the first 12 hex characters of the token's SHA-256. Absent when
  `source = "none"`.
- `set_unix`: when the runtime token was set. Absent unless `source = "runtime"`.
- `expires_unix`: the token's `exp` claim, if it parses as a JWT. Otherwise absent.

Errors:

- `400`: empty token, whitespace or control characters (it has to be a valid
  HTTP header value), or longer than 65 535 bytes (the PS3.7 User Identity
  length field is a u16).
- `409`: the backend is the local archive, which presents no token
  (`effective_token` passes the client token straight through there).
- `415`: the body is not `application/json`. axum's `Json` extractor already
  returns this.

Rotator example:

```sh
curl -sf -X PUT http://127.0.0.1:8090/api/backend/auth-token \
     -H 'Content-Type: application/json' \
     -d "{\"token\":\"$(issue-token)\"}"
```

---

## Implementation

### 1. A mutable token holder: `src/backend/token.rs` (new)

```rust
/// The fallback credential a relaying backend presents for clients that
/// presented none: the `config.toml` value, optionally replaced at runtime
/// through the admin API.
pub struct FallbackToken {
    configured: Option<Arc<str>>,
    runtime: RwLock<Option<Runtime>>,
}

struct Runtime { token: Arc<str>, set_unix: u64 }
```

- `current(&self) -> Option<Arc<str>>`: runtime if set, else configured.
  This is a read lock plus an `Arc` clone per operation, which is negligible
  next to a network round trip. `std::sync::RwLock` is enough; arc-swap is
  not a dependency and is not needed.
- `set(&self, token)`, `clear(&self)`, `status(&self) -> TokenStatus`.
- `fingerprint(token)` and the best-effort `exp` decode: split on `.`, base64url
  the middle part, read `exp`. Use the `base64` crate, which is already a
  dependency. Don't use `jsonwebtoken` here; it wants a key.

Unit tests: runtime overrides configured; clear goes back to configured;
`status` never contains the token; `exp` is extracted from a JWT and ignored
for anything else.

### 2. `src/backend.rs`: hold it and resolve through it

- Add `token: Arc<FallbackToken>` to `Backend::DicomWeb` and `Backend::Dimse`.
  Build it in the constructors (~lines 323 and 352) from
  `config.auth_token`. `config.auth_token` stays in the config structs as the
  *initial* value. From then on it is read only to seed `FallbackToken`.
- `effective_token` can no longer return a `&'a str` borrowed from the config.
  Change it to return a small owned-or-borrowed value:

  ```rust
  enum Credential<'a> { Client(&'a str), Fallback(Arc<str>), None }
  impl Credential<'_> { fn as_deref(&self) -> Option<&str> { … } }
  ```

  Each of the ~12 call sites (`let token = self.effective_token(token);`,
  lines 499–759) becomes
  `let cred = self.effective_token(token); let token = cred.as_deref();`.
  The code after that line stays the same.
- `relays_without_fallback_token()` reads `token.current().is_none()`. Its one
  caller (the pipeline `on_settled` warning at startup,
  [pipeline/mod.rs:66](../pipeline/mod.rs)) keeps its meaning. Reword that
  warning slightly: a token may still arrive through the API later.
- `pub fn fallback_token(&self) -> Option<&Arc<FallbackToken>>`: `None` for the
  archive. This is what the admin route uses.

### 3. Echo reads the holder, not the config

Both echo paths read `config.auth_token` directly today:
[backend/dimse.rs:313](../backend/dimse.rs) (the `PoolKey` for the echo) and
[dicomweb/client/echo.rs:46](../dicomweb/client/echo.rs). Pass the current
token in from `Backend::echo` instead. Otherwise the gateway's own health check
keeps presenting the expired token after a rotation, and the backend starts to
look unreachable.

The admin config page's *Probe* button ([probe/mod.rs](../probe/mod.rs)) is
about the **draft** configuration. It keeps using the draft's `auth_token`.

### 4. DIMSE idle pool: purge the old token's associations

`PoolKey` carries the token ([dimse_assoc.rs:152](../backend/dimse_assoc.rs)).
After a rotation no new request matches the old key, so its idle associations
are never reused and just wait out their idle timeout, holding pool permits
until then. Add `IdlePool::retain_token(&self, keep: Option<&str>)`. It releases
every idle association whose key carries a *fallback* token other than `keep`,
and leaves client-token keys alone. `PUT` and `DELETE` call it.
Associations that are busy at the moment of rotation finish normally on the
old token. They were authenticated at A-ASSOCIATE time, so this is correct.

The DICOMweb side needs nothing: each request carries the header afresh.

### 5. Retrieve cache: keep hits across a rotation

The retrieve cache keys entries on the SHA-256 of the effective token
([retrieve_cache.rs:78](../backend/retrieve_cache.rs)). After every rotation,
each entry filled under the fallback token becomes unreachable. With a token
that rotates hourly, the cache would be useless for exactly the clients this
feature serves.

The fallback token stands for one identity (the gateway's own) whatever its
current value is. So when the credential is `Credential::Fallback`, the cache
fingerprints a fixed marker (`"fallback"`) instead of the token value. Client
tokens are fingerprinted as before, so plan 28's Decision 6 still holds: an
entry is never served to a *client* token other than the one that filled it.
Plumbing: the cache calls take the `Credential` (or a precomputed fingerprint)
instead of `Option<&str>`.

*Caveat to document:* if an operator swaps the fallback token for one with a
different identity at the backend, rather than a fresh token for the same
identity, cached entries filled under the old identity are still served.
Restarting the instance (or clearing the cache directory) resets that.

### 6. Admin routes: `src/admin/token_routes.rs` (new)

- `get_token`, `put_token`, `delete_token`, using the `ApiError` pattern of
  [sop_class_routes.rs](../admin/sop_class_routes.rs).
- `AdminState` has no backend today, only `GatewayState`. Add
  `fallback_token: OnceLock<Arc<FallbackToken>>` to `GatewayState`, set at
  startup for a relaying backend. This follows the existing
  `learned_sop_classes` / `archive_store` pattern
  ([tui/state.rs:270-276](../tui/state.rs)). Unset → `409`.
- After `set`/`clear`: purge the idle pool (step 4), then log at `info` with the
  fingerprint and source. Never log the token.
- Push an event to the live feed ("Backend token replaced, fingerprint …") so
  the admin UI's log view shows rotations. Optional; the `info` log line is
  enough if wiring the event is awkward.

### 7. `src/admin/server.rs`: routing and the session/CSRF exemption

- Register the three routes when `opts.allow_token_api` is true.
- In `require_session`, treat `/api/backend/auth-token` as *machine API*. Skip
  the login check and the CSRF-header check, the way `is_public` does for
  `/health`. Use a separate `is_machine_api(path)` rather than adding the
  path to `is_public`, so "public pages" and "unauthenticated write API" stay
  two distinct, greppable ideas.
- Why skipping CSRF does not expose the endpoint to any web page in the
  operator's browser: `PUT`/`DELETE` and a JSON content type are not CORS
  "simple" requests. A cross-origin page cannot send them without a
  preflight, and the admin listener answers no preflight. `GET` returns no
  secret. The one remaining browser-borne route is DNS rebinding, already
  open for the whole admin UI (STRIDE item 17). This endpoint inherits that
  finding and does not widen it. Fixing item 17 (a `Host` allow-list) would
  cover it too.

### 8. Config

- `[admin] allow_token_api: bool`, default `false` (`AdminConfig`,
  [config.rs:1276](../config.rs)), carried into `AdminOptions`.
- Web config editor: a checkbox on the Admin tab next to `allow_config_write`
  / `allow_restart` ([form.rs](../admin/form.rs),
  [draft.rs](../config_edit/draft.rs)).
- The backend tabs' `auth_token` field keeps editing the `config.toml` value.
  Add a hint under it: "Can be replaced at runtime via the admin API; a
  runtime token is not shown here and is lost on restart."

### 9. Documentation

- `doc/manual/04_authentication.md`: under the plan 17 injection subsection,
  add "Rotating the token at runtime": the API, the switch, the
  memory-only behaviour and the rotator example.
- `doc/manual/03_configuration_reference.md`: `allow_token_api` in `[admin]`.
- `doc/manual/06_operations.md`: rotation and what `source: "config"` after
  a restart means.
- `doc/stride`: a new item. Unauthenticated token write on the admin listener,
  mitigated by the off-by-default switch, loopback default, optional
  admin mTLS and the non-simple-request CORS argument. Residual risks:
  DNS rebinding (item 17), and any local process on the host can replace the
  token.
- `doc/arc42`: one ADR, "runtime fallback token, memory-only".
- `doc/dcs/08_security.md` §8.8: the forwarded fallback token may change at
  runtime.

---

## What stays the same

- The relay-if-the-client-sent-one rule from plan 17, and the SEND-RS
  destination rule.
- The archive backend, frontend authentication, `[auth]`, `src/auth.rs`.
- The outbound QIDO/WADO/STOW clients and `establish_association*`. They
  still receive an `Option<&str>` per call.
- Associations already open at the moment of rotation.

## Verification

- `cargo build --all-targets`, `cargo test`, plus the unit tests from steps 1,
  4 and 5:
  - `effective_token` precedence with a runtime token set: the client wins,
    then the runtime token, then the configured one.
  - The idle-pool purge releases only stale fallback keys.
  - A cache hit survives a rotation for fallback credentials and still misses
    for a different client token.
- **Rotation end to end, DICOMweb backend:** scratch instance with
  `allow_token_api = true` against a mock HTTP backend that logs
  `Authorization`. A DIMSE C-FIND with no User Identity carries token A. `PUT`
  token B. The next C-FIND carries B, with no restart and the same process run
  id on `/health`.
- **DIMSE backend:** same against `dcmqrscp` (or the PROXY PACS). After `PUT`,
  the next A-ASSOCIATE-RQ carries a type-5 User Identity with B. The idle
  association opened under A is released, not reused.
- **Client token precedence:** a client presenting its own JWT is relayed
  unchanged before and after a `PUT`.
- **DELETE:** goes back to the `config.toml` value (`source: "config"`), or to
  no token (`source: "none"`).
- **Restart:** after a restart, `GET` reports `source: "config"`.
- **Switch off:** with `allow_token_api = false`, all three routes return `404`.
  With an admin login configured, the endpoint works without a session and the
  rest of the UI still demands one.
- **Echo:** after rotating to a token the mock backend accepts and expiring the
  old one, the backend echo stays green.
- **No leak:** grep the log and `/api/events` output for the token value.
  There must be no hits.

## Later (not in this plan)

- Authentication for the machine API: a static API key or a client-certificate
  identity on the admin listener scoped to this endpoint, or bind it to a
  separate loopback-only listener.
- Optional persistence to a state file outside the config watcher's reach
  (e.g. `<data_dir>/fallback-token`), so a restart does not fall back to a
  stale `config.toml` token.
- Gateway-side refresh (OAuth client-credentials against the issuer), which
  would remove the external rotator altogether.
