# Plan 19 — Browser administration and observation UI

> *Status: steps 1–5 implemented (2026-09-11/12). Step 6 is largely already
> true on the save path. Step 7's tray half is done (2026-09-12); its asset
> half was already true from step 2.*

## Scope

Replace the day-to-day use of `dicom-gateway-config` (egui) and the terminal UI
with a browser interface served **by each gateway instance itself**, covering
both live observation and configuration.

Decided constraints:

| Decision | Choice |
|---|---|
| Coverage | Observation **and** configuration |
| Serving model | Embedded in each instance, on its own admin port |
| Reach | LAN, TLS + login (client certificates optional on top) |
| Frontend stack | Server-rendered HTML + SSE + minimal vanilla JS, no npm |
| Applying changes | Write the file, then restart the service on request |
| Bootstrap / repair | `dicom-gateway-config` (egui) stays for offline use |
| Service lifecycle | The tray stays (discovery, install/start/stop, elevation) |

Out of scope: replacing the tray, a cross-instance overview page, retiring the
observe socket (the tray and `dicom-gateway attach` keep using it).

**Open question:** the attach TUI was not marked "keep". This plan assumes it
survives untouched — it is already written, it is the only way to watch a
gateway over bare SSH, and `src/tui/wire.rs` is the adapter the web UI reuses,
so nothing is saved by deleting the renderer.

## Feasibility

Favourable:

- **The observation half is nearly free.** `src/snapshot.rs` already defines the
  complete wire model (`Hello`, `Snapshot`, `ConfigDto`, `ScpAssocDto`,
  `TransferDto`, `LogLineDto`, `TlsCertDto`) as plain serde types with no
  gateway dependencies, and `src/tui/wire.rs` already converts live
  `GatewayState` into them. The admin server runs *in-process*, so it reads
  `GatewayState` directly — no socket, no second protocol.
- **The poll protocol is already incremental.** `since_log_seq` /
  `since_xfer_seq` plus the `log_seq` / `xfer_seq` high-water marks are exactly
  what an SSE client needs, gap detection included.
- **No new stack.** `axum`, `axum-server`, `rustls`, `tower-http` and
  `toml_edit` are all present.
- **Per-instance identity is solved.** Every instance is one `*.toml`;
  `src/instance.rs` derives its names from the config path.

Costly:

- **`Config` has no serializer.** It derives `Deserialize` only. The egui editor
  writes through `toml_edit` to preserve comments and ordering; the web editor
  must do the same, which means that logic has to be shared, not rewritten.
- **The editor's intelligence lives in the binary crate.** Echo probes
  (`src/bin/config_gui/echo.rs`, 418 lines), peer certificate retrieval
  (`cert_retrieve.rs`, 268), self-signed generation and TLS warnings
  (`app.rs:837-940`), field models and validation (`models.rs`, `utils.rs`) are
  all inside `dicom-gateway-config` and unreachable from the service.
- **No native file picker in a browser.** `rfd` dialogs for certificates, keys,
  CA bundles and the archive directory have to become a server-side path
  browser — a sensitive surface in its own right.
- **Self-restart is platform-asymmetric.** See step 6.
- **A stopped instance serves no page.** Accepted: the egui editor is the
  repair tool. This is the single largest limitation of the embedded model and
  should be stated in the manual, not hidden.

## Architecture

A **separate listener and router**, never nested into the DICOMWeb frontend:

```
[admin] listener  :8443 ──► axum Router
                              ├─ session auth (+ optional mTLS)
                              ├─ CSRF
                              ├─ GET  /            dashboard (HTML)
                              ├─ GET  /events      SSE: incremental snapshots
                              ├─ GET  /config      editor (HTML)
                              ├─ POST /config      validate → write → report
                              ├─ POST /config/test  echo / probe helpers
                              ├─ POST /restart     graceful exit, supervisor restarts
                              └─ GET  /logs        rotated log files
```

Sharing the DICOMWeb router or its port is explicitly rejected: that router is
the internet-exposed surface plan 18 hardens, and its `require_auth` is
AE-title-scoped data access, not administration.

New module `src/admin/` in the binary crate (next to `src/observe/`), because
`GatewayState` and `tui::wire` live there.

---

# Implementation

## Step 1 — `[admin]` configuration section — **done**

```toml
[admin]
enabled      = false            # off unless asked for
bind_addr    = "127.0.0.1:8443"
tls_cert     = "certs/admin.pem"   # both set ⇒ HTTPS; neither ⇒ plain HTTP
tls_key      = "certs/admin-key.pem"
require_client_cert = false        # reuses [frontend] tls_client_ca
session_ttl_minutes = 60
allow_config_write  = true         # false ⇒ read-only dashboard
allow_restart       = true

[[admin.users]]
name = "operator"
# argon2id PHC string, written by `dicom-gateway admin passwd`
password_hash = "$argon2id$v=19$m=19456,t=2,p=1$..."
```

**Refuse to start the listener** when `bind_addr` is not loopback and either TLS
material is missing or `users` is empty. Log an error and leave the gateway
running — same discipline as the observe endpoint, which never blocks DICOM
service.

**Done when:** a loopback-bound instance serves the UI; a LAN-bound instance
without TLS or users logs a refusal and serves nothing; DICOM traffic is
unaffected in both cases.

## Step 2 — Live observation endpoint — **done**

- `GET /events` — SSE. On connect, send the `Hello`-equivalent payload
  (`ConfigDto`, pid, version, uptime); then every ~1 s send a `Snapshot` built
  by `tui::wire` from the cursors the client reports back, so a client that
  fell behind the ring buffer detects the gap exactly as the TUI does.
- `GET /api/snapshot` — one-shot JSON, for scripting and as the SSE fallback.

The page renders the same panels the TUI does: open SCP associations, in-flight
counters (`http_active`, `scu_active`, `dw_backend_active`, `archive_active`),
incoming/outgoing transfers, the log ring with level filtering, frontend TLS
certificate details, and FHIR subscriptions.

Subscription deletion is gated on `[observe] allow_control`, reusing the
existing flag rather than inventing a second one.

**Done when:** two browsers watching one instance show identical live state; a
client reconnecting after a 60 s pause is told it has a gap rather than shown a
silently truncated log.

**As built** (`src/admin/`, ~1100 lines including the page):

| Route | Purpose |
|---|---|
| `GET /` + `/assets/{app.js,style.css}` | The page. No framework, no npm, no CDN |
| `GET /api/events` | SSE: one `hello`, then a `snapshot` per second |
| `GET /api/snapshot` | One-shot JSON, for scripting and as the no-JS answer |
| `GET /api/hello` | Identity and static configuration |
| `GET /api/sop-class` | SOP class UID → name, so the page carries no dictionary |
| `GET /api/subscriptions` | FHIR subscriptions |
| `DELETE /api/subscriptions/{id}` | Gated on `[observe] allow_control` |
| `GET /health` | Liveness |

The dashboard is tabbed like the configuration page — Overview, Transfers,
Associations, Log, TLS, Subscriptions — with the last two greyed and explaining
themselves when the instance has no certificate or no archive.

Its Overview tab draws the instance's shape: all three frontends left and all
three backends right, the unused ones dashed and unwired so the picture reads
the same on every deployment; frontend boxes left, backend right,
joined by curved connectors measured from the boxes themselves (SVG over HTML,
not an SVG diagram — the boxes carry live counters). With the archive backend
the DIMSE and DICOMWeb frontends meet at a junction before the archive, since
they are two doors into one store; FHIR takes its own dashed line. Any other
backend gets a single connector. Below 760px the columns stack and the lines are
dropped rather than looping back on themselves.

Incoming and outgoing transfers are one list, newest first, with a direction
column and a filter — they are two halves of one story, and reading them side by
side meant comparing timestamps across two tables.

Notes from the implementation:

- The listener runs **in-process** and calls `tui::wire::capture` directly, so
  no socket sits between the page and the state, and the observe protocol is
  untouched (`PROTOCOL_VERSION` unchanged).
- The live feed ends itself when the shutdown watch fires, rather than holding
  the graceful-shutdown handle open behind an idle browser tab. Measured: 13 ms
  to shut down with no client, 17 ms with a live feed attached.
- Every value reaching the DOM goes through `textContent`. Peer AE titles and
  log messages are attacker-supplied, and this page is the one place they are
  rendered into markup.
- A CSP of `default-src 'self'` is served, which is what keeps the no-CDN
  promise enforceable rather than merely intended.
- The listener does **not** inherit the `[frontend]` certificate. It did at
  first, and the result was that enabling the UI on a TLS-configured instance
  silently produced an HTTPS port: a browser opened at `http://` received
  `15 03 03 00 02 02 32` — a TLS `decode_error` alert — which renders as two
  unreadable characters and no diagnosis. TLS is now a direct consequence of
  `admin.tls_cert` + `admin.tls_key`, and the startup log prints the full URL.
- `DELETE` additionally requires an `X-DICOM-Gateway-Admin` header. It forces a
  CORS preflight that this server does not answer, so another origin cannot
  reach the route in a browser the operator has open on both — a stand-in for
  the CSRF token that arrives with step 5.

## Step 3 — Extract the editor's logic into the library — **done**

The prerequisite for not having two divergent config editors. Move, without
behaviour change:

| From | To |
|---|---|
| `config_gui/echo.rs` | `src/probe/` — DIMSE C-ECHO, DICOMWeb, FHIR, FHIR OAuth |
| `config_gui/cert_retrieve.rs` | `src/probe/cert.rs` |
| `app.rs` self-signed generation | `src/pki.rs` (rcgen) |
| `app.rs:886` TLS warnings, `utils.rs` validation | `src/config_edit/validate.rs` |
| `models.rs` field model + `toml_edit` round-trip | `src/config_edit/document.rs` |

`dicom-gateway-config` then becomes a thin egui view over the same crate. This
is the largest single chunk of work in the plan and buys the guarantee that
the browser and the desktop editor cannot drift apart.

**Done when:** the egui editor is unchanged in behaviour and the extracted
modules have no `egui`/`eframe`/`rfd` in their dependency graph.

**As built.** The table above held roughly; the destinations settled as:

| Moved to | Contents |
|---|---|
| `src/probe/mod.rs` | `DimseTarget`, `DicomWebTarget`, `dimse_echo`, `dicomweb_echo`, `fhir_echo`, `fhir_oauth_echo` |
| `src/probe/cert.rs` | `RetrievedServerCert`, `BackendTlsTarget`, `retrieve_dimse` / `retrieve_dicomweb` / `retrieve_https`, `persist_trusted_ca` |
| `src/pki.rs` | `CertDetails`, `self_signed` |
| `src/config_edit/mod.rs` | `toml_edit` helpers, text helpers, endpoint/path normalisation |
| `src/config_edit/validate.rs` | `FrontendTlsDraft`, `frontend_tls_warnings`, `client_ca_file_warning` |

`src/bin/config_gui/` went from 3549 to 2512 lines; `echo.rs` and
`cert_retrieve.rs` are gone entirely, `utils.rs` is a 30-line shim, and what
remains of the binary is the egui view. The library grew 1622 lines, of which
roughly 450 are tests these functions never had.

Decisions taken during the move:

- **The probes take the fields as typed, not a parsed `Config`.** A form
  mid-edit is routinely not yet valid, and both editors have text. The probe
  validating and returning the operator's message is the honest split; the
  alternative pushes the same parsing into each caller.
- `dicomweb_echo` returns a named `DicomWebEchoOutcome` rather than the old
  `(String, String, &str)` — three same-typed fields in a row are easy to hand
  back in the wrong order.
- `retrieve_fhir_server_cert` and `retrieve_fhir_oauth_cert` were the same
  function on different fields; they are now one `retrieve_https`.
- `BackendTlsTarget` moved into the library with the file-naming rule attached
  to it (`ca_file_name`), since the name of a persisted CA file is a shared
  convention, not a GUI detail.
- `toml_edit`, `rcgen` and `time` moved out of the "Config GUI" block in
  `Cargo.toml`: they are library dependencies now.

**Not verified:** the egui editor was type-checked, and every pure function it
lost is covered by the library's tests, but the GUI itself was not launched —
doing so opens a window on the operator's desktop.

## Step 4 — Configuration editor in the browser — **done**

Server-rendered form generated from the same field model. On POST:

1. Parse and validate into `Config`; on failure re-render with errors, write
   nothing.
2. Apply the changes through `toml_edit` onto the on-disk document, preserving
   comments and ordering.
3. Write `config.toml.bak`, then write the new file atomically (temp + rename).
4. Re-render showing which changes are pending a restart.

Path fields get a **server-side browser rooted at an allowlist** — the config
directory, the log directory, the archive directory and any directory already
referenced by the current config — plus free-text entry with an existence and
readability check. The browser must not walk outside those roots, and must not
serve file contents.

The probe buttons (C-ECHO, DICOMWeb, FHIR, OAuth, retrieve peer certificate)
become POST endpoints over the step-3 modules. Note these are authenticated
SSRF primitives by construction; they must honour the same destination checks
the SEND-RS guard uses (plan 18, step 8).

**Done when:** a comment-rich config survives a round-trip byte-identical apart
from the edited values; an invalid form writes nothing; `.bak` holds the prior
version.

**As built.** The shared half went into the library alongside step 3's modules:
`ConfigDraft` in `src/config_edit/draft.rs` now holds the whole field model plus
`read`, `apply`, `check`, `write` and `write_checked`. `src/bin/config_gui/`
dropped to 1777 lines (from 3549 originally) and its `save`/`reload` are now
six-line wrappers. The web half is `src/admin/form.rs` (field descriptors and
form→draft), `config_page.rs` (rendering) and `config_routes.rs` (routes).

- **One test guards the whole form**: `every_rendered_field_is_also_applied`
  submits a value for every field the page renders and asserts each one came
  back. A field rendered but not applied would silently discard what the
  operator typed, which is worse than not offering it.
- **Trailing comments now survive.** `table["k"] = value(v)` replaces the item,
  and the item owns the trailing `# comment` on that line — so the old GUI
  quietly stripped those on every save. All 38 assignment sites go through a
  `set_value` helper that carries the decoration over. This is a fix to
  behaviour that shipped, not just to new code.
- **Checked before written.** The rendered document is parsed as a `Config` and
  validated before anything touches the disk; the message names the table and
  the missing field. An instance that cannot start serves no page to fix itself
  from, so this check is the difference between an editor and a footgun.
- **The restart is already automatic.** `spawn_config_watcher` has always
  restarted the process when the file changes, so a save from the browser
  restarts the instance within ~2 s with no new code — verified end to end.
  Sessions do not survive it, and the page says so before you press Save.
- **Probes run on a blocking thread.** They are synchronous and the HTTP ones
  build a runtime of their own, which panics on a reactor worker; the DIMSE one
  blocked the very worker pool its target SCP needed to answer. `spawn_blocking`
  fixes both, and all three probes then answer correctly against a live peer.
- **The path picker is rooted** at the configuration's folder, the log directory
  and the archive, canonicalising before the check, and never returns file
  contents. `/etc` is refused with 403.
- **`[admin]` and `[observe]` are not editable from the browser** and are left
  untouched by a save. Locking yourself out of the UI from inside the UI would
  be a poor way to discover it works.
- **JWT clients are editable**, as repeating rows named
  `auth.client.<row>.<field>`. "Add client", "Remove" and "Issue token" are
  submit buttons carrying an `action`, so the server works from the values on
  screen rather than the file, and none of them writes anything — only Save
  does. A token is signed, its hash stored in the draft, and the token itself
  shown once in its own block; it is never logged. Issuing one turns `[auth]`
  on and mints `secret_key` when blank, since a token must be signed by
  something. Verified end to end: the issued token authenticates a QIDO request
  against the restarted instance (200), while no token and a wrong token both
  get 401.
- A post carrying no client rows at all — a probe, say — is not read as "delete
  every client"; there is a test for that, because the alternative silently
  empties the list.
- The other repeating entries (allowed callers, C-MOVE destinations) are still
  shown read-only on a Lists tab and preserved verbatim.
- **The form is a tab bar, one tab per section.** Each section and field carries
  a rule (`select:backend.mode=0;checked:fhir.enabled`) that the server
  evaluates to decide what the page arrives with, and the script re-evaluates on
  every change so switching a mode updates the bar without a round-trip.
- **An inapplicable tab is disabled, not removed**, and carries its reason as a
  tooltip — someone looking for the archive settings should learn they are a
  backend mode away rather than wonder where the section went. A test asserts
  every conditional section has a reason, and another that no mode combination
  leaves the bar with nothing selectable.
- Fields inside a tab *are* hidden when they do not apply, by the `hidden`
  attribute and never by `disabled`: a disabled control is not submitted, so
  disabling would silently clear the settings of the mode the operator is not
  looking at. Every panel stays in the document whichever tab is open.
- The open tab travels in a hidden field, so a save reopens where the operator
  was; if a mode change makes the open tab unavailable, the script moves to the
  first one that is.
- The form posts its CSRF token in a hidden field, because no HTML form can set
  a header; `/config` is therefore exempt from the header check in the
  middleware and verifies the token in the handler instead.

## Step 5 — Authentication and sessions — **done**

- **Passwords:** argon2id via a new `argon2` dependency. SHA-256 (already in
  tree for token hashes) is not acceptable for passwords. Hashes are written by
  a new `dicom-gateway admin passwd <user>` subcommand and by the egui editor —
  plaintext never enters the TOML.
- **Sessions:** opaque 128-bit random token in an in-memory store, cookie with
  `__Host-` prefix, `Secure`, `HttpOnly`, `SameSite=Strict`. Sessions do not
  survive a restart; that is correct behaviour, not a defect.
- **CSRF:** per-session token in every form, checked on every state-changing
  POST. `SameSite=Strict` alone is not relied on.
- **Login throttle:** reuse plan 18's `AuthThrottle` design, keyed on source
  address, so the admin port cannot be brute-forced.
- **Optional mTLS:** when `require_client_cert = true`, reuse
  `FrontendClientAuthMode` and `[frontend] tls_client_ca` from plan 13. The
  certificate gates the connection; the password still gates the session.

**Done when:** a wrong password is rate-limited; a session cookie stolen from a
cleartext context is impossible (the listener refuses cleartext off loopback);
a POST without the CSRF token is rejected.

**As built** (`src/admin/auth.rs`, `src/admin/passwd.rs`, ~700 lines with tests):

- `dicom-gateway admin passwd <name>` prompts twice without echoing (crossterm
  raw mode, so no new dependency) and prints a `[[admin.users]]` block. It does
  not write the config: that is the browser editor's job, and doing it from two
  places before step 4 exists would mean two `toml_edit` round-trips to keep in
  step. A non-TTY stdin falls back to a line read, so deployment can script it.
- **Configuring any account switches the UI to requiring a login**, loopback
  included. With none, it is served open and says so at `WARN` — the same
  posture as the observe socket, where the OS decides who may connect. This
  keeps "enable it and look" working on a workstation without leaving a mode
  where the operator believes there is a login and there is not.
- Unknown accounts are verified against a real dummy hash, so a wrong user name
  and a wrong password cost the same time and cannot be told apart.
- **A lapsed session also closes the live feed it opened.** The middleware runs
  at connect time only, and an SSE connection outlives it by design; without
  the per-tick re-check a tab left open would stream indefinitely on a session
  that had expired. Measured: feed closes at the TTL to the second.
- The CSRF token is minted per session — and per *process* when no login is
  configured, so the page's own controls keep working in open mode while a
  cross-origin caller, which cannot read the page, still cannot guess it.
- Cookies are `HttpOnly; SameSite=Strict`, and `Secure` only under TLS: setting
  `Secure` on the plain-HTTP loopback default would stop the browser returning
  the cookie at all. No `__Host-` prefix for the same reason.
- Five failures from one address lock it out for five minutes; a success clears
  the counter. Both outcomes log the account and peer.

Left for later: the login form itself is exempt from CSRF (a browser posting it
has no session and no token yet), so login-CSRF — an attacker silently signing
a victim into *the attacker's* account — is not prevented. It is a nuisance
rather than a disclosure here, and the fix is a one-time token in the form.

## Step 6 — Apply-and-restart

The process does not restart itself directly. It exits with a **sentinel exit
code** through the existing graceful-shutdown path (`watch` channel, SIGINT
semantics, archive WAL flush) and lets the supervisor bring it back.

- **Linux:** the generated unit already carries `Restart=on-failure` and
  `RestartSec=5` (`src/service_ctl/unix.rs:105-106`), so a nonzero sentinel exit
  is restarted with **no unit change and no change to already-installed units**.
  Foreground runs simply exit and say so.
- **Windows:** the SCM does not restart a service that stops cleanly, and a
  service cannot start itself while still running. `install`
  (`src/service_ctl/windows.rs:37`) must additionally call
  `ChangeServiceConfig2` with `SERVICE_CONFIG_FAILURE_ACTIONS` plus
  `SERVICE_CONFIG_FAILURE_ACTIONS_FLAG`, so a nonzero exit counts as a failure
  and triggers the restart action. Existing installations need a reinstall; the
  UI must detect the absence of failure actions and grey out the restart button
  rather than exiting into a dead service.

The browser polls the admin port until it answers again, then reloads.

**The known blind spot:** if the written config is valid TOML but the instance
cannot start with it (a port already bound, an unreadable certificate), the
restart leaves nothing serving the admin UI. Mitigations: validate hard before
writing, keep `.bak`, surface the restart risk in the confirmation dialog, and
document the egui editor as the repair path.

**Done when:** an apply-and-restart on Linux returns a live UI within ~10 s; on
Windows the same, or the button is disabled with an explanation.

## Step 7 — Pages, assets and the tray

- Templates as `include_str!`-embedded HTML with a tiny formatting layer — no
  npm, no `build.rs`, cross-compilation unchanged. One CSS file, one JS file,
  both embedded.
- JS does three things only: consume the SSE stream, patch table rows, and
  filter the log. No framework, no bundler, no CDN (the UI must work on an
  isolated network).
- The tray gains **"Open web UI"** per instance, reading `[admin] bind_addr`
  from that instance's config — it already parses every config it discovers
  (`src/bin/service_gui/discovery.rs`). Greyed out when `[admin] enabled` is
  false or the instance is stopped.

**Done when:** the UI renders correctly with no internet access; the tray opens
the right instance's URL.

### As built — the tab reorganisation (2026-09-12)

Eleven flat tabs asked an operator to hold the whole configuration in their head
to find one field, so they became two levels: **Frontend** (Mode, DIMSE
Frontend, DICOMWeb Frontend, FHIR, Authentication, TLS), **Backend** (Mode,
DIMSE Backend, DICOMWeb Backend, Archive, plus Lists when the file has any) and
**Logging**.

Only the top level is a tab strip. Each group opens a card holding its sections
as a left-hand list beside the open panel — two stacked tab strips read as two
competing bars, so the second level became navigation *inside* the area it
controls. The panel drops its own frame; the card is the frame.

The sections share one grid cell (`.panels > .panel { grid-area: 1/1 }`), so the
area keeps the height of the tallest and the Save button below it does not jump
between sections. Closed ones are `visibility: hidden` rather than carrying the
`hidden` attribute — `visibility` still takes them out of the tab order and the
accessibility tree, but keeps the space reserved, and the stylesheet's global
`[hidden] { display: none !important }` would not. Open/closed is therefore a
class, in both the renderer and `config.js`.

Fixed on the way past: `render_lists` hard-coded `hidden` on its panel, so saving
from the Lists tab marked the tab current and left the area blank.

`Section` gained a `group` and, more importantly, a stable `key`. Titles are no
longer unique — both groups have a "Mode" — and keys are what the markup, the
`tab` round-trip and the probe dispatch use. Only the section key is state: the
open group follows from it, so there are not two things that could disagree.

This surfaced a live bug. `render_probe` matched on the section *title*
(`"DIMSE backend"`, `"FHIR"`) while the sections were called `"DIMSE Backend"`
and `"FHIR Frontend"`, so the `match` fell through to `_ => return` and **no
Test-connection button had ever rendered**, despite the manual documenting them.
A `match` arm that matches nothing is not a compile error. Several relevance
tests asserted on the same prose titles and were vacuous for the same reason —
`visible()` now reports keys, and `every_dispatch_key_names_a_real_section`
pins the dispatch.

### As built — the tray half

Prompted by the question of whether the server belonged in the service at all
once several instances run side by side. It does: the tray is a desktop
application acting for a logged-in user and deliberately never elevated, so
hosting the server there would mean no UI on a headless host, a pkexec prompt on
a console nobody is sitting at for every save, and one credential with write
access to every instance's configuration. What the tray *is* uniquely able to do
is see the whole folder at once, so that is what it got:

- `AdminConfig::browse_url()` (library, so both binaries share the rule) turns a
  `bind_addr` into a URL, rewriting a wildcard bind to loopback — `0.0.0.0` is
  an address to listen on, not one to browse to.
- `model::AdminLink` carries that URL plus the instance's `listen_refusal()`, so
  the row can say *why* there is no UI rather than leaving it in a log.
- The row shows the URL and a **Web UI** button; the tray menu gains **Open web
  UI**. A refusal disables the menu entry outright — a tray menu has nowhere to
  explain itself — while the window's button stays visible with the reason in
  its tooltip.
- `discovery::ports()` now counts the admin port, so the existing cross-instance
  conflict banner covers it. Only an *enabled* UI claims one.
- `ConfigDraft` gained `AdminEdit` (`enabled`, `bind_addr`, `tls_cert`,
  `tls_key`, and a read-only account count), surfaced in `dicom-gateway-config`
  as **Browser admin UI**. Accounts stay out of both editors: a password field
  invites a plaintext password into the file, and `admin passwd` hashes it.
- `validate::admin_warnings()` does not re-derive the rules — it builds an
  `AdminConfig` and calls `listen_refusal()`, so the editor's warning, the tray's
  tooltip and the gateway's startup error are the same string by construction.
  Verified live: the gateway refused a `0.0.0.0` bind with exactly the text the
  editor shows.
- `apply()` writes `[admin]` only when it is switched on or the file already has
  the table, so configurations that never wanted a UI do not grow the section —
  while one that has it can still record `enabled = false`.

---

# Security posture

The admin listener is a new, privileged, internet-reachable-by-mistake surface
on a product that already runs a publicly exposed archive. Rules:

1. `enabled = false` by default. An instance that is not asked for a UI has no
   extra port.
2. Non-loopback binding requires TLS material and at least one user, enforced at
   startup, not documented as a recommendation.
3. Never behind the same reverse proxy as the DICOMWeb frontend, and never on
   the same port. The manual must say so explicitly.
4. The service process writes its own configuration file. On Windows that is
   LocalSystem writing a file the operator owns — the file's ACL is what keeps
   this honest, and `install` should not loosen it.
5. The path browser is rooted, non-recursive outside its roots, and never
   returns file contents.
6. Every configuration change and restart is logged at INFO with the
   authenticated user name.

# Order

1. ~~Step 1 (config section)~~ — done.
2. ~~Step 2 (observation)~~ — done.
3. ~~Step 5 (auth)~~ — done; the UI may now leave loopback.
4. ~~Step 3 (extraction)~~ — done.
5. ~~Step 4 (config editor)~~ — done.
6. ~~Step 7 (tray)~~ — done; the assets half was already true from step 2.
7. Step 6 (restart) — the save path already restarts via the config watcher.
   What remains is Windows failure actions and an explicit restart button for
   restarting *without* a configuration change. **Next.**

Steps 1, 2, 5 and 7 constitute a shippable "web dashboard" release that retires
the TUI for desktop use; of these only step 7 (polish, tray entry) remains.
Steps 3, 4 and 6 constitute the "web configuration" release that retires
day-to-day use of the egui editor.

# Effort

| Step | Rough size |
|---|---|
| 1 Config section | ~150 lines |
| 2 Observation + SSE | ~400 lines server, ~250 HTML/JS |
| 3 Extraction into the library | ~1040 lines moved, ~450 new in tests |
| 4 Config editor | ~800 lines server, ~150 JS, ~700 moved into the library |
| 5 Auth/sessions/CSRF | ~450 lines, 1 new dependency (argon2) |
| 6 Restart | ~200 lines, Windows failure actions |
| 7 Assets, tray item | ~200 lines |

# Docs to update

- `doc/manual/06_operations.md` — the web UI, its limits, the stopped-instance
  blind spot.
- `doc/manual/03_configuration_reference.md` — `[admin]`.
- `doc/manual/04_authentication.md` — admin users vs DICOMWeb clients; they are
  different credential stores and must not be confused.
- `doc/manual/05_tls.md` — admin certificate, optional client certificates.
- `doc/dcs/08_security.md` — the new surface and its threat model.
- `architecture/arc42` — building block view gains the admin server.
