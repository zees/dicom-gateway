# Plan 18 — Hardening the DICOMWeb frontend for internet exposure

> *Status: not started.*

## Scope

The archive (`backend.mode = "archive"`) is exposed to the internet behind a
TLS-terminating reverse proxy that forwards cleartext HTTP. Registered vendors
are trusted participants; vendor attribution is handled outside the archive.

**Threat model: third-party attackers** — no credential, or a leaked one.

Out of scope: tenant separation, per-vendor quotas, inter-vendor authorization,
OIDC/OAuth2 migration (plan 07), gateway-terminated mTLS (plan 13 — unusable in
this topology, since TLS terminates at the proxy). Client certificates checked
by the proxy (D9) can be passed on to the gateway and its audit trail; that,
and ATNA strict mode behind a proxy, is plan 43's amendment *TLS terminated by
a reverse proxy*, which builds on step 2.

## Middleware order

Current (`src/dicomweb/server/mod.rs:236-260`), outermost first:

```
TraceLayer → limit_concurrency → track_http_request → require_auth → handler
```

Target:

```
TraceLayer
  → resolve_client_ip      (step 2)  inserts ClientIp extension
  → auth_throttle          (step 3)  429 for a blocked source
  → request_shape          (step 1)  413
  → limit_concurrency      (changed) keys on ClientIp, not ConnectInfo
  → track_http_request
  → require_auth           (changed) records outcome, logs
  → handler
```

The throttle check sits **outside** `limit_concurrency` so a blocked source does
not take a concurrency permit; it *records* from inside `require_auth`, where
the outcome is known. Both share `Arc<AuthThrottle>` on `AppState`.

---

# Implementation

## Step 1 — Request timeout and body cap

**Config** (`[frontend.dicomweb]`):

```toml
max_request_bytes    = "512MB"   # 0 disables; use the existing de_size parser
request_timeout_secs = 600       # 0 disables
```

**Body cap** — two-step, in a new middleware:

1. Reject with `413` when `Content-Length` exceeds the limit, before reading the
   body.
2. Wrap the body in `http_body_util::Limited` for chunked uploads with no
   `Content-Length`.

`DefaultBodyLimit` alone is insufficient: the STOW handler takes the raw `Body`
and streams it through `multer` (`src/dicomweb/server/stow/handlers.rs:54-75`)
rather than using a buffering extractor.

**Timeout** — `tower_http::timeout::TimeoutLayer`. Add the `timeout` feature to
the existing `tower-http` dependency.

**Done when:** oversized `Content-Length` → 413 with no body read; a chunked body
over the limit is cut off; a request at exactly the limit succeeds; a handler
exceeding the timeout is severed.

## Step 2 — Trusted-proxy client IP resolution

New module `src/dicomweb/server/client_ip.rs`.

**Config** (`[frontend.dicomweb]`):

```toml
trusted_proxies = ["127.0.0.1/32", "::1/128"]   # default: [] — headers ignored
```

**Algorithm**, starting from the TCP peer address:

1. Peer **not** in `trusted_proxies` → peer is the client; ignore any forwarding
   header.
2. Peer **is** trusted → parse `X-Forwarded-For` and RFC 7239 `Forwarded: for=`,
   walk **right to left**, skip entries that are themselves in
   `trusted_proxies`; the first untrusted entry is the client.
3. Header absent, empty, malformed, or all entries trusted → fall back to the
   peer address.

Insert the result as `ClientIp(IpAddr)` in request extensions.

**Changes:** `limit_concurrency` (`src/dicomweb/server/mod.rs:82-111`) reads
`ClientIp` instead of `ConnectInfo<SocketAddr>`.

**Startup guard:** when `bind_addr` is not loopback and `trusted_proxies` is
empty, `warn!` once.

**Done when:** untrusted peer ignores XFF; trusted peer with one hop resolves;
a chain whose rightmost entries are trusted resolves to the first untrusted one;
all-trusted chain falls back to peer; malformed and empty headers fall back;
IPv6 bracket form in `Forwarded: for=` parses; an attacker-supplied XFF from an
untrusted peer does not change the result.

## Step 3 — Failed-authentication throttle

New `AuthThrottle` in `src/limits.rs`, alongside `PeerLimiter`.

**Config** (`[auth.throttle]`):

```toml
enabled               = true    # default true when [auth] is present
max_failures          = 10      # within the window
window_secs           = 60
block_secs            = 60      # first block
block_max_secs        = 900     # ceiling after escalation
escalation_reset_secs = 3600    # clean time before the level decays
max_tracked_ips       = 10000
never_block           = []      # defaults to trusted_proxies
```

**Behaviour:**

- Sliding failure window per resolved client IP. `max_failures` inside
  `window_secs` blocks for `block_secs`.
- Each subsequent block doubles, capped at `block_max_secs`. The level decays to
  zero after `escalation_reset_secs` with no new block.
- A successful authentication clears that source's failure window; the
  escalation level decays only on the timer.
- Blocked → `429` + `Retry-After: <remaining>`, returned **immediately**. No
  sleep, no tarpit, no delayed reply — a held request occupies a task,
  a connection and (inside `limit_concurrency`) a permit.
- IPs in `trusted_proxies` or `never_block` are never blocked.
- Table capped at `max_tracked_ips`; evict by oldest last-seen, preferring to
  retain actively-blocked entries. Periodic sweep of expired entries — same
  shape as `AppState::start_cleanup_task`.
- Blocks are keyed on source IP only. Never on AE title or token.

**Done when:** `max_failures` failures trip a block; the next request gets 429
with a sane `Retry-After`; the block expires; a success inside the window clears
the counter; a second block is longer and never exceeds `block_max_secs`; an IP
in `never_block` is never blocked; the table honours `max_tracked_ips`; a
blocked request does not acquire a concurrency permit (a legitimate client still
gets through while a blocked source hammers).

## Step 4 — Auth-failure logging and counters

`src/dicomweb/server/auth.rs:61,65` currently return a bare `StatusCode` and
emit nothing.

**Logging:** one `warn!` per failure with `client_ip`, `reason`
(`missing` | `malformed` | `unknown` | `expired`), `method`, `uri`. Nothing
derived from the token, not even a prefix. Stable prefix so the line is
greppable by fail2ban/CrowdSec; ship the filter regex in the docs.

Rate-limited per source: at most N lines/second, then one summary line per
window (`"…and 4,812 further failures from 203.0.113.7"`).

**Counters** in `GatewayState` (`src/tui/state.rs:174-208`), alongside
`http_active`: `auth_failures_total`, `auth_throttled_total`,
`blocked_sources_now`. Surface in the TUI and the `attach` observer.

**Done when:** a burst of failures produces bounded log output plus a summary
line; failure and throttle counters increment separately.

## Step 5 — Token expiry and signature verification

`validate_token` (`src/auth.rs:77-84`) currently only looks up
`hex(SHA-256(token))`. New order:

1. Structural check — is it a JWT at all?
2. Verify the HMAC-SHA256 signature against `auth.secret_key`; honour `exp` and
   `nbf` when present (with clock-skew leeway).
3. Hash lookup, which remains authoritative for identity.

**Config** (`[auth]`):

```toml
token_lifetime_days = 0   # 0 = non-expiring (current behaviour, the default)
```

`generate_token` (`src/auth.rs:52-64`) sets `exp` when non-zero. Tokens already
issued carry no `exp` and keep working.

Applies to the DIMSE frontend too — `src/dimse/auth.rs:63` calls the same
function.

**Done when:** a token with a valid hash but invalid signature is rejected; an
expired token is rejected; a token without `exp` is accepted; a token minted
with `token_lifetime_days` carries `exp`.

## Step 6 — Revocation without a restart

Add `revoked = true` to a `[[auth.clients]]` entry, and reload the `[auth]`
section on `SIGHUP` (Unix) / a service control signal (Windows).

**Done when:** a client marked revoked is rejected after a reload, with no
process restart and no dropped in-flight transfers.

## Step 7 — Constant-time token comparison

Replace the `==` scan in `src/auth.rs:81` with `subtle::ConstantTimeEq` over the
decoded bytes, evaluating every entry rather than short-circuiting. New
dependency: `subtle = "2"`.

**Done when:** the correct token is still accepted and a near-miss differing only
in the final byte is rejected.

## Step 8 — SEND-RS switch and destination SSRF guard

**Config** (`[frontend.dicomweb]` or `[archive]`, whichever fits the GUI better):

```toml
enable_send_rs = false   # Supplement 248 is in Public Comment
```

When disabled, do not register the six SEND-RS routes
(`src/dicomweb/server/mod.rs:207-216`) and drop SEND-RS from the capabilities
document — same pattern as `changes_enabled`.

When enabled, guard the destination in `handle_post_send`
(`src/dicomweb/server/send/handlers.rs:100-140`), which today accepts any
parseable URL: resolve the host and refuse loopback, link-local, metadata
(169.254.169.254), RFC1918 and IPv6 ULA; re-check at connect to defeat DNS
rebinding. Same check STRIDE recommendation #1 specifies for FHIR subscription
endpoints.

Also stop attaching the caller's token to third-party destinations
(`src/push.rs:182`).

**Done when:** the routes 404 when disabled and are absent from capabilities; a
destination resolving to a private or link-local address is rejected with 400;
a public destination still works.

## Step 9 — `allow_delete` default

`archive.allow_delete` defaults to `true` (`src/config.rs:454-455`). Either flip
the default to `false`, or require it to be set explicitly when the DICOMWeb
listener is not bound to loopback.

**Done when:** a config with no `allow_delete` key and a non-loopback bind either
disables DELETE or fails to start with a message naming the key.

---

# Deployment

## D1 — Bind the listener to loopback or a private interface

`frontend.dicomweb.bind_addr`. Makes the proxy the only path and keeps
`trusted_proxies` a tight set.

## D2 — Forwarded headers

```nginx
proxy_set_header X-Forwarded-For $remote_addr;   # overwrite
proxy_set_header X-Forwarded-Proto $scheme;
```

Not `$proxy_add_x_forwarded_for`, which appends whatever the client sent.

## D3 — Read timeouts

```nginx
client_header_timeout 10s;
client_body_timeout   30s;
send_timeout          30s;
```

These, not the step-1 timeout, are the slowloris defence — the gateway-side
timeout has to stay generous for large WADO retrieves.

## D4 — Rate and connection limits

```nginx
limit_req_zone  $binary_remote_addr zone=dicomweb:10m rate=20r/s;
limit_conn_zone $binary_remote_addr zone=dicomconn:10m;

location / {
    limit_req  zone=dicomweb burst=40 nodelay;
    limit_conn dicomconn 16;
}
```

## D5 — Body size

```nginx
client_max_body_size 512m;   # match max_request_bytes
```

## D6 — TLS

TLS 1.2+ only, modern cipher suites, HSTS.

## D7 — Restrict methods and paths

There is one `frontend.dicomweb` listener (`src/config.rs:108`), so the gateway
cannot serve a reduced surface itself. Allow at the proxy only what vendors use;
return 405 otherwise.

## D8 — fail2ban / CrowdSec

Filter on the step-4 log line prefix. Ship the regex and a jail stanza in the
manual.

## D9 — Optional: client certificates at the proxy

Purely a proxy config change; the gateway is unchanged and still decides access
by token.

```nginx
ssl_client_certificate /etc/nginx/vendor-ca.pem;
ssl_verify_client on;
ssl_crl            /etc/nginx/vendor-crl.pem;
ssl_verify_depth   2;
```

Revocation is a serial added to `ssl_crl`. Traefik's CRL support is more
limited — check the version before committing to it.

---

# Order

1. Step 1 (timeout + body cap) — the only unauthenticated DoS available today
2. Step 2 (client IP) — before the proxy goes in front; every per-source control
   depends on it
3. Steps 3 and 4 (throttle, visibility)
4. D1–D8
5. Steps 5–7 (token lifecycle)
6. Steps 8 and 9 (surface reduction)
7. D9 if wanted

Steps 8, 9 and D1–D8 are independent of everything else and can land at any
point.

---

# Docs to update

- `doc/manual/04_authentication.md` — `[auth.throttle]`, `token_lifetime_days`,
  `revoked`, revocation procedure
- `doc/manual/03_configuration_reference.md` — all new keys
- `doc/manual/` — new deployment section covering D1–D9
- `doc/stride/04_findings_dicomweb.md` — the `D3`/`D12`/`D13` row and the
  "no global request-size cap" paragraph
- `doc/stride/08_recommendations.md` — items 5 and 7
- `architecture/arc42/08_crosscutting_concepts.md`
- `README.md`
- Config GUI — new keys that should be editable
