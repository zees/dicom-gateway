# Plan 29 — Remove the desktop config editor (`dicom-gateway-config`)

> *Status: built 2026-09-27, uncommitted. All decisions were taken the same
> day (the owner confirmed D1, D3 and D4 and proposed D2a). Verified live on
> scratch instances: probe → Trust → retest against a self-signed HTTPS
> backend, and allowed callers add/remove/save on an archive instance. Not
> verified: the tray's Certificate dialog and Edit button on screen (covered by
> unit tests only), `config.js` in a real browser, and anything on Windows.*

> *Deviations from the steps below: the STRIDE model gets no admin-UI finding,
> because it does not cover the admin UI at all yet. It now lists the admin UI
> as out of scope. Probes now resolve relative certificate paths against the
> config folder, as the gateway does, not against the working directory.
> Added ADR-19.*

## Goal

The browser admin UI (plan 19, `src/admin/`) now edits `config.toml` through
the same library code (`config_edit`) as the egui desktop editor. Keeping two
editors costs a GUI binary, three GUI dependencies and a second set of docs.
Remove `dicom-gateway-config` from the project. The tray
(`dicom-gateway-tray`) stays, and so does egui/eframe, which the tray uses.

## What the desktop editor does that the web UI does not

Comparing `src/bin/config_gui/` with `src/admin/config_page.rs` /
`config_routes.rs`:

| Feature | Desktop editor | Web UI | Library code only used by the desktop editor |
|---|---|---|---|
| Edit general / frontend / backend / auth / JWT tokens | yes | yes | — |
| Connection tests (DIMSE, DICOMweb, FHIR, FHIR OAuth) | yes | yes | — |
| Archive **allowed callers** | editable | read-only, "edit in `dicom-gateway-config`" (`config_page.rs:662`) | — |
| `[admin]` section (bind, cert, key) | editable | not shown (by design: port choice) | — |
| **Generate self-signed frontend certificate** | yes (`show_cert_dialog`) | no | `src/pki.rs`, `rcgen`, `time` (runtime deps) |
| **Fetch & trust a backend's CA** (TOFU prompt) | yes (`show_backend_cert_prompt_dialog`) | no | `probe::cert::retrieve_*`, `persist_trusted_ca` |
| Edit a config whose instance is **not running** / won't start | yes | no — a stopped instance serves no page (`06_operations.md:61`) | — |
| Pick one of several `*.toml` in the folder | yes | n/a (one page per instance) | — |

The last row is the real functional loss: first-time setup and repairing a
config that no longer starts fall back to a text editor.

## Decisions

| # | Question | Decision |
|---|---|---|
| D1 | Allowed callers: port editing to the web UI, or leave read-only? | **Port it.** Small: the draft already holds `archive.allowed_callers`; add add/remove rows like the C-MOVE destinations table. |
| D2a | Self-signed certificate generation: where? | **Tray.** It runs while the instances are stopped, already links the library and draws with egui, so `show_cert_dialog` moves over nearly unchanged. It covers the case the web UI never can: the admin listener's *own* certificate, which must exist before the web UI starts. Targets: frontend (DIMSE + DICOMweb share one pair) and `[admin]`. Limitation: a headless server has no tray, so it uses `openssl` (documented). |
| D2b | Backend CA trust (trust on first use after a failed echo): where? | **Web UI connection test.** The trust prompt belongs to a failed connection test, and those run in the web UI. When a TLS echo fails and no CA is set, the result shows the server certificate (`probe::cert::retrieve_*`) and a **Trust** button, which calls `persist_trusted_ca` and fills in `tls_ca_cert` in the form. Like every other field, it is written only on Save. Needs `allow_config_write`. |
| D3 | `[admin]` editing and first-time setup | **Tray cert dialog + Edit.** The tray's "Certificate… → Admin UI" writes `admin.tls_cert`/`tls_key`. The bind address is edited in the `.toml` through the tray's **Edit** button (D4); *Getting started* shows a minimal `[admin]` block. |
| D4 | Tray's per-instance **Edit** button (`render.rs:310`, `service.rs:237`) | **Open the `.toml` in the desktop's default editor** via `opener::open` (already a dependency, used by `logs.rs`). Works whether or not the instance runs; the existing **Web UI** button covers the running case. |

## Steps

### 1. Web UI: allowed callers editable (D1)

- `src/admin/config_page.rs`: turn `render_lists` into an editable table (AET,
  IP, remove button, "Add caller"), mirroring the C-MOVE destinations panel.
- `src/admin/form.rs`: parse the rows back into
  `draft.archive.allowed_callers`.
- Drop the "Edit these in `dicom-gateway-config`" note.
- Test: round-trip a config with two callers, add one, remove one; comments
  and unrelated tables survive (existing `toml_edit` round-trip tests pattern).

### 2a. Tray: create self-signed certificate (D2a, D3)

- New `src/bin/service_gui/cert.rs`: `CertDialogState { instance, target,
  details }` with `target: Frontend | Admin`, and the dialog from
  `config_gui/dialogs.rs:21-113`. Prefill as `open_cert_dialog` does
  (`config_gui/app.rs:279`): the CN is the instance name plus the target, and
  the SANs are `localhost`, `127.0.0.1`, `::1` plus the host of the target's
  bind address if it is not a wildcard. Move `merge_csv_values` along with it.
- Generate: `pki::self_signed`, then write
  `<instance>-<target>-selfsigned-{cert,key}.pem` next to the `.toml`. Then
  `ConfigDraft::read` → set `frontend.tls_cert/key` (plus
  `tls_dimse_enabled` / `tls_dicomweb_enabled` for the active listeners) or
  `admin.tls_cert/key` → `write_checked`. This is the same save path as the web
  UI (keeps the `.bak`, round-trips comments, refuses a config that would not
  start).
- Don't overwrite existing `.pem` files silently: if one exists, the dialog
  asks before replacing it.
- `render.rs`: a per-instance **Certificate…** button (or a menu next to
  Edit) with Frontend / Admin UI. Admin UI only when `[admin]` is enabled.
  Frontend only when the instance has a TLS-capable frontend.
- Running instance: on Linux the config watcher restarts it. On Windows
  nothing does until plan 27 lands, so after writing the tray says
  "restart the instance to use the new certificate".
- Show the result (paths written or error) in the tray's existing status line.

### 2b. Web UI: trust a backend's CA from a failed connection test (D2b)

- `config_routes.rs` connection-test handler: when a TLS probe fails and the
  target has no `tls_ca_cert`, also call `probe::cert::retrieve_dimse` /
  `retrieve_dicomweb` / `retrieve_https` and return the certificate summary
  (subject, issuer, serial, validity, SANs, SHA-256 fingerprint) with the
  error.
- New `POST /config/trust` (session + `allow_config_write`): fetches the
  certificate again server-side (it never trusts a chain the browser sends
  back), checks the fingerprint matches the one shown, then calls
  `persist_trusted_ca` into the config directory. Returns the path, which the
  page puts into the form's `tls_ca_cert` field. For the DICOMweb backend it
  also applies `apply_dns_san_fallback` and `tls_server_name` like the desktop
  editor did (`config_gui/dialogs.rs:194-217`).
- `config_page.rs` / `assets`: render the certificate and a **Trust & retry**
  button under the failed test result.
- Security: this writes a file next to the config, so it gets the same guard as
  Save. Add it to the STRIDE archive findings (`doc/stride/06_*`).

### 3. Tray: replace the Edit launcher (D4)

- `src/bin/service_gui/service.rs`: replace `open_config_editor` (spawns
  `dicom-gateway-config`) with `opener::open(config)`; rename accordingly.
- `render.rs:312`: hover text "Open this configuration in the default editor".
- `discovery.rs:26`: reword the comment that cites `dicom-gateway-config`'s
  folder-scan rule (state the rule directly).

### 4. Delete the binary

- `git rm -r src/bin/config_gui/ src/bin/doc/config_gui_plan.md`.
- `Cargo.toml`: remove the `[[bin]] dicom-gateway-config` entry and the
  `eframe`/`egui`/`rfd` block comment "Config GUI"; **keep** `eframe` and
  `egui` (tray), **remove** `rfd` (only the config GUI uses it). Reword the
  "shared by the desktop editor and the browser one" comment above
  `toml_edit`.
- `Cargo.lock` updates via build.

### 5. Library comments that name the desktop editor

- `src/auth.rs:39,50`: `generate_secret_key` / `generate_token` are now called
  from `admin::config_routes` — drop the "called from the GUI binary" comments
  and the `#[allow(dead_code)]`.
- `src/config.rs:1338`: reword the `PERF_OPERATIONS` placement rationale (the
  web UI config page is now the other consumer; check whether the constant can
  move next to `OpKind` — if the admin UI is in the same crate, the "does not
  link the gateway" argument is gone).
- `src/admin/form.rs:21`, `src/admin/config_routes.rs:72` ("Fix the file, or
  use `dicom-gateway-config`" → "Fix the file in a text editor"),
  `src/admin/config_page.rs:662` (gone with step 1).
- `src/config_edit/`: module docs that say "shared by both editors".

### 6. Build and install scripts

- `build_all.sh`: drop the `--bin=dicom-gateway-config` line (plain
  `cargo build --release` builds the rest).
- `INSTALL.md`: binaries table and deployment layout tree → two binaries.
- `install-service.sh` / `.ps1`, `uninstall-services.ps1`: check for copies of
  the binary (grep found none, re-check at build time).
- `~/app/DICOMGateway` deployment: delete the stale `dicom-gateway-config`
  binary there on next deploy (manual, not part of the commit).

### 7. Documentation

- `README.md:77`: tokens are issued in the admin UI (Frontend → Authentication).
- `doc/manual/index.md:45`, `01_getting_started.md` (§ Config GUI → replace
  with "minimal config + enable `[admin]`, then use the browser"),
  `03_configuration_reference.md` (§ Config GUI at :348 removed; :281, :287
  reworded), `04_authentication.md` (Config GUI steps → admin UI steps,
  "auto-generated by Config GUI" → "by the admin UI"),
  `05_tls.md:114` (certificate generation → tray, CA trust → web UI connection test, plus `openssl` commands for headless servers),
  `06_operations.md:61,86,90,120`.
- `doc/manual/use_cases/*.md`: each "Config GUI setup" section becomes
  "Admin UI setup" (tab names from the web form); screenshot placeholders
  updated to the web UI.
- `doc/dcs/08_security.md:134`, `doc/openapi.yaml:1350`: token issuer.
- `doc/stride/index.md:26`, `01_introduction.md:22`: remove the GUI from
  scope notes; token generation now happens in the admin UI, which *is* in
  scope — check `07_findings_platform.md` for the `secret_key` finding.
- `architecture/arc42/` 01, 02 (three binaries → two), 03 (context diagram
  node `CGUI`), 04 (UIs row), 05 (building block row, `config_edit` note),
  06 (sequence participant). These files already have uncommitted edits —
  apply on top, don't overwrite.
- Old plans (`plan-01`, `03`, `07`, `11`, `13`) are history: leave unchanged.

## Verification

1. `cargo build --release` produces only `dicom-gateway` and
   `dicom-gateway-tray`; `cargo clippy --all-targets` clean; `cargo test`.
2. `git grep -n -i 'dicom-gateway-config\|config_gui\|config gui'` returns
   only historic plans.
3. Web UI: edit allowed callers on the archive instance, save, reload —
   callers and file comments preserved; restart succeeds.
4. Tray: **Edit** opens the `.toml` in the default editor, for both a running
   and a stopped instance.
5. Tray, instance stopped: **Certificate… → Admin UI** writes the pair and
   `[admin] tls_cert/key`; start the instance; browser connects over HTTPS
   (after accepting the self-signed cert). Same for **Frontend** with DIMSE-TLS
   and DICOMweb HTTPS listeners. A config the tray would break is refused.
6. Web UI: DICOMweb backend over TLS with no CA → the test fails and shows the
   certificate → **Trust & retry** → the CA file is written, the field is
   filled, the retest passes → Save persists it. With
   `allow_config_write = false` there is no Trust button.
7. Windows: tray Edit, the certificate dialog and the build still compile (cross-check on Windows, as all
   tray Windows code is unverified on Linux).
