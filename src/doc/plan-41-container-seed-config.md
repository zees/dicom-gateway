# Plan 41 — Seeding the configuration from environment variables

> *Status: **plan written 2026-10-21**, nothing built.*

## Context

Running the gateway in a container means configuring it without editing a
file by hand first. The usual way to do that is environment variables in
`compose.yaml` or a Kubernetes manifest.

There are two ways to let env vars into the configuration. The first is to
apply them as **overrides** on every start, on top of `config.toml`. That
conflicts with the web config editor ([config_routes.rs](../admin/config_routes.rs),
[draft.rs](../config_edit/draft.rs)), which treats `config.toml` as the only
source. Every env-set field would have to become read-only, and in a container
configured mostly through env vars the editor would be mostly unusable. The
Clients page has the same problem, because it writes `[[auth.clients]]` to the
file.

This plan takes the second way: **env vars only seed the file.** On first
start, when the configuration file does not exist yet, the gateway writes it
from the env vars plus the built-in defaults. From then on that file, on a
mounted volume, is the only source. The web UI edits it and the gateway
restarts itself, exactly as it does outside a container. Nothing in the editor
has to know about env vars.

### Design decisions

1. **The env vars are read only when the file is missing.** When the file
   exists, `DICOM_GATEWAY__*` vars are ignored. The gateway logs a warning
   that names the ignored keys (never their values), so an operator who
   changes `compose.yaml` and wonders why nothing happened finds out from the
   log. To re-seed, delete the file.
2. **Key mapping.** `DICOM_GATEWAY__` followed by the TOML path, with `__`
   between the levels, upper case:
   `DICOM_GATEWAY__FRONTEND__SCP__AE_TITLE=GW` → `[frontend.scp] ae_title = "GW"`.
   A single `_` belongs to the key name (`ae_title`, `bind_addr`), which is why
   the levels need `__`. Each name is lower-cased to get the TOML key.
3. **Value typing.** The value is parsed as a TOML value (`11112` becomes an
   integer, `true` a boolean, `["c_get"]` an array,
   `[{aet="MOD1", ip="10.0.0.5"}]` an array of tables). If it does not parse,
   it is taken as a plain string, so `http://pacs:8080/dicomweb` needs no
   quoting. A string that happens to parse as something else (`"true"`,
   `"123"` as an AE title) needs TOML quotes in the value: `'"123"'`.
4. **Lists of tables are set whole.** `archive.allowed_callers`,
   `move_destinations`, `admin.users`, `auth.clients` and
   `frontend.scp.pipelines` are given as one inline TOML array. There is no
   per-element addressing (`…__ALLOWED_CALLERS__0__AET`); a deployment that
   needs that much structure should mount a file instead.
5. **The seeded file is checked before it is written.** It goes through
   `parse_file` + `validate`, the same path the gateway takes at startup. An
   env var with an unknown key is a hard error, not a silently ignored key (see
   step 2). If any check fails, nothing is written and the gateway exits with a
   message that names the env var. A half-seeded file would be worse than
   none: on the next start it would no longer be seeded.
6. **Secrets stay out of the seeded file, as file references.** Docker and
   Kubernetes secrets arrive as files (`/run/secrets/<name>`). Rather than a
   live env override (which would bring back the problem this plan avoids),
   the TOML schema learns a `*_file` sibling for each secret, e.g.
   `auth_token_file = "/run/secrets/pacs_token"`. The gateway reads it on every
   start. The seed writes the *reference*, not the content, for an env var
   ending in `_FILE`: `DICOM_GATEWAY__DICOMWEB__AUTH_TOKEN_FILE=/run/secrets/pacs_token`.
   The value lives in exactly one place, and the editor shows where it comes
   from (step 4).
7. **The seeded file is written `0600`.** It can hold an `[auth] secret_key`
   and password hashes. It is written atomically (temporary file + rename)
   next to the target, so a crash during seeding leaves no partial file.

---

## Environment variables

| Variable | Meaning |
|---|---|
| `DICOM_GATEWAY__<PATH>` | One configuration key, as described in decisions 2–4 |
| `DICOM_GATEWAY__<PATH>_FILE` | Only for the secret keys of step 1: write `<key>_file = "<value>"` |

A convenience pair for the admin account (`DICOM_GATEWAY_ADMIN_USER` /
`DICOM_GATEWAY_ADMIN_PASSWORD_FILE`) is open decision 2.

Example `compose.yaml` (shipped as `docker/compose.yaml`):

```yaml
services:
  gateway:
    image: dicom-gateway:latest
    command: ["--config", "/data/gateway.toml", "--no-tui"]
    volumes:
      - gateway-data:/data
    ports:
      - "11112:11112"
      - "5136:5136"
      - "8443:8443"
    secrets: [pacs_token]
    environment:
      DICOM_GATEWAY__NAME: "Ward 3 gateway"
      DICOM_GATEWAY__FRONTEND__MODE: both
      DICOM_GATEWAY__FRONTEND__SCP__AE_TITLE: GW-WARD3
      DICOM_GATEWAY__BACKEND__MODE: dicom_web
      DICOM_GATEWAY__DICOMWEB__BASE_URL: http://pacs:8080/dicomweb
      DICOM_GATEWAY__DICOMWEB__AUTH_TOKEN_FILE: /run/secrets/pacs_token
      DICOM_GATEWAY__ADMIN__ENABLED: "true"
      DICOM_GATEWAY__ADMIN__BIND_ADDR: 0.0.0.0:8443
secrets:
  pacs_token:
    file: ./pacs_token.txt
volumes:
  gateway-data:
```

---

## Implementation

### 1. Secret file references: `src/config.rs`

Add an optional `*_file: Option<PathBuf>` next to each secret:

| Section | Secret | New key |
|---|---|---|
| `[dicomweb]` | `auth_token` | `auth_token_file` |
| `[dimse_client]` | `auth_token` | `auth_token_file` |
| `[fhir.oauth]` | `client_secret` | `client_secret_file` |
| `[auth]` | `secret_key` | `secret_key_file` |

- `resolve_paths` anchors them like the TLS paths.
- A new `resolve_secret_files(&mut Config)` runs in `parse_file` after
  `resolve_paths`. It reads each file, trims one trailing newline (Docker
  secrets usually end with one), and stores the result in the existing field,
  so nothing after loading changes. `auth.secret_key` stays a `String`. It
  needs a `#[serde(default)]` so that `secret_key_file` alone is accepted.
- `validate`: having both the inline value and `*_file` is an error that names
  both keys. So is an unreadable or empty file, and the message names the path.
- The plan 40 runtime token is unaffected. It still replaces whatever the
  configuration supplied, whether inline or from a file.
- `admin.users[].password_hash` gets no `_file`: a hash is not a secret in the
  same sense, and the list is set whole anyway.

Tests: file read and newline trimmed; relative path anchored at the config
folder; both keys set → error; missing file → error naming the path.

### 2. The seed: `src/config_seed.rs` (new)

```rust
/// Write `path` from the `DICOM_GATEWAY__*` environment, if it does not exist yet.
pub fn seed_if_missing(path: &Path, env: impl Iterator<Item = (String, String)>)
    -> Result<SeedOutcome>;

pub enum SeedOutcome {
    /// The file existed. Lists the env keys that were therefore ignored.
    Existing { ignored: Vec<String> },
    /// No file and no env vars: nothing to do (startup fails as today).
    NothingToSeed,
    /// The file was written from these keys.
    Seeded { keys: Vec<String> },
}
```

- The environment is passed in, not read through `std::env`, so the tests can
  give it a fixed list.
- Build a `toml_edit::DocumentMut`. It is already a dependency, and the editor
  uses it, so the seeded file looks like the files the editor writes. Each var
  becomes one key path. Create intermediate tables as needed. When two vars
  address the same key, or a var addresses a key inside a value another var
  set (`…__ARCHIVE` set to an inline table, and `…__ARCHIVE__DIR`), refuse it.
- Put a header comment at the top: "Seeded from environment variables on
  <date>. This file is now the configuration; the variables are no longer
  read. Delete it to seed again."
- **Unknown keys.** `Config` does not use `deny_unknown_fields`, so a typo
  (`…__DICOMWEB__BASEURL`) would be written and silently ignored. Deserialize
  the seeded text through the `serde_ignored` crate (small, dtolnay) and refuse
  any ignored path, naming the env var it came from. *(Alternatively, add
  `deny_unknown_fields` to every config struct. That would also catch typos in
  hand-edited files, but it would break existing files that still carry keys
  dropped by earlier plans. Decide before building.)*
- Then `parse_file` on the text (through a helper that takes the text and the
  path, so `resolve_paths` anchors as it will at startup), and `validate`.
- Write the file `0600` (on Unix; Windows has no equivalent and is not a
  container target) and atomically, as decision 7 says.
- `_FILE` handling: accepted only for the four keys of step 1, and written as
  `<key>_file`. On any other key it is an error, because `TLS_CERT_FILE` and
  the like would be a guess at what the operator meant.

Unit tests: path mapping and `__` splitting; value typing (integer, bool,
array, inline array of tables, a URL as a plain string, a quoted string
`'"123"'`); a conflicting pair refused; an unknown key refused; nothing is
written when `validate` fails; existing file → `Existing` with the key names,
file untouched; `_FILE` on a secret writes the reference and on a TLS key is
refused.

### 3. Startup: `src/main.rs`

- Call `config_seed::seed_if_missing(&config_path, std::env::vars())` before
  the first `config::parse_file` at [main.rs:195](../main.rs). Do *not* call it
  for `service`, `admin passwd`, `pipeline-test` or `attach`. Those must never
  create a file.
- Logging is not up yet at that point (it is configured from the file). Keep
  the outcome and log it right after `init_logging`: `info` "configuration
  seeded from N environment variables" with the key names, or `warn` "N
  DICOM_GATEWAY__ variables ignored because <path> exists" with the key names.
  A seed *error* goes to stderr and exits non-zero. There is no log file yet,
  and the container runtime collects stderr.
- `restart_process` re-execs with the same environment. The file exists by
  then, so a restart never seeds again. This needs no change.
- The config watcher's initial mtime is taken after seeding, so the seed write
  does not trigger a restart. Check that the order holds.

### 4. Editor: show file-sourced secrets — `src/admin/form.rs`, `src/config_edit/draft.rs`

- `draft.rs` reads `*_file` into the draft next to the inline value, so the
  editor knows where a secret comes from.
- `form.rs`: when `*_file` is set, the secret field is replaced by a read-only
  line, "Read from `/run/secrets/pacs_token` at startup", plus a *Clear*
  action that removes the reference so a value can be typed in. Saving with
  the reference in place leaves both keys alone. Typing into the inline field
  while a reference is set is refused by `validate`'s both-keys rule.
- The *Probe* button ([probe/mod.rs](../probe/mod.rs)) builds the draft's
  config through the same loader, so it reads the file too. Check that.

### 5. Admin UI reachable from outside the container

Inside a container the admin listener has to bind `0.0.0.0`, because a
published port reaches the container's own interface, not its loopback.
`AdminConfig::listen_refusal` ([config.rs](../config.rs)) then requires TLS
and an account. Seeding has to be able to supply both:

- **Account:** `DICOM_GATEWAY__ADMIN__USERS='[{name="ops", password_hash="$argon2id$…"}]'`
  works with the generic mechanism. In `compose.yaml`, though, every `$`
  has to be written `$$`, which is easy to get wrong. See the open decisions.
- **TLS:** either point `ADMIN__TLS_CERT` / `ADMIN__TLS_KEY` at mounted files,
  or let the seed generate a self-signed admin certificate into the volume
  (`pki::self_signed`, already used by the onboarding code). See the open
  decisions.
- `allow_network_without_tls` stays available for a container behind a
  TLS-terminating reverse proxy. Document that this is the case it is meant
  for.

### 6. Container image: `docker/` (new)

- `docker/Dockerfile`: multi-stage. A `rust:<pinned>` builder runs
  `cargo build --release --bin dicom-gateway` with only the server features.
  The tray and service GUI binaries are not built. The runtime stage is
  `debian:<pinned>-slim` with `ca-certificates`, a non-root `gateway` user,
  `/data` as `VOLUME` and working directory, and the listener ports as
  `EXPOSE`. `ENTRYPOINT ["dicom-gateway"]`,
  `CMD ["--config", "/data/gateway.toml", "--no-tui"]`.
- `HEALTHCHECK` against the admin `/health` only works when the admin UI is on.
  Leave it out of the image and show it in `compose.yaml` as a commented
  example.
- `docker/compose.yaml` as shown above, plus `docker/README.md`: seeding, the
  re-seed rule, secrets, the volume layout (config, `logs/`, `pki/<instance>/`,
  archive, learned SOP classes all under `/data`).
- Check that `cargo build` in the image does not need the GUI system libraries
  (the tray's GTK and appindicator dependencies). If it does, the server
  binary's dependencies need to be gated behind a feature first.
- CI: a Forgejo job that builds the image on `main`. Pushing to a registry is
  left for later.

### 7. Documentation

- `doc/manual/03_configuration_reference.md`: the `*_file` keys; a section
  "Seeding from environment variables" with the mapping rules and examples.
- `doc/manual/06_operations.md`: running in a container, the re-seed rule,
  backups of `/data`.
- `doc/arc42`: an ADR, "env vars seed the configuration once; the file stays
  the only source", recording why overrides were rejected (the editor).
- `doc/stride`: the seeded file holds secrets → `0600`; `*_file` keys widen
  what the gateway reads at startup to operator-named paths (the same trust as
  the TLS paths).

---

## What stays the same

- `config.toml` is the only source of configuration at runtime. The editor,
  the Clients page, the config watcher and the self-restart all work
  unchanged.
- Installs outside containers. Without `DICOM_GATEWAY__*` vars,
  `seed_if_missing` returns `NothingToSeed` and startup is the same as today,
  including the error for a missing file.
- The tray app and service tools. They read the file directly and never seed.

## Verification

- `cargo build --all-targets`, `cargo test`, plus the tests from steps 1 and 2.
- **Seed:** `docker compose up` with the example, with an empty volume. The
  file appears in the volume as `0600` with the header comment. DIMSE C-ECHO
  and a QIDO through the gateway work.
- **Re-start:** change an env var in `compose.yaml` and recreate the
  container. The file is unchanged, and the log carries the "ignored" warning
  naming that key.
- **Web UI edit survives:** change the AE title in the web editor and save. The
  instance restarts in the container. After `docker compose down && up` the
  new AE title is still in effect.
- **Secret file:** `auth_token_file` relays the token from the secret (check
  with a mock backend logging `Authorization`). The editor shows the read-only
  reference. Grep the seeded file and the log for the token value: there must
  be no hits.
- **Refusals:** a typo'd key, an invalid enum value and a conflicting pair each
  stop the container with a stderr message naming the env var, and leave no
  file behind.
- **Admin over the published port:** with the account and TLS supplied
  through seeding, the admin UI is reachable from the host at
  `https://localhost:8443/`.

## Open decisions

1. **Unknown keys:** the `serde_ignored` check in the seed only, or
   `deny_unknown_fields` everywhere (step 2)?
2. **Admin account:** generic `ADMIN__USERS` only (with `$$` escaping in
   compose), or a convenience pair `DICOM_GATEWAY_ADMIN_USER` +
   `DICOM_GATEWAY_ADMIN_PASSWORD_FILE` (a *plaintext* password from a secret
   file, hashed at seed time with `admin::auth::hash_password`)?
3. **Admin TLS:** generate a self-signed admin certificate during seeding when
   the admin UI is on, binds non-loopback and has no certificate given, or
   always require one to be mounted?

## Later (not in this plan)

- An explicit re-seed switch (`DICOM_GATEWAY_SEED=force`), if deleting the
  file turns out to be too blunt.
- Publishing the image to a registry from CI.
- A Helm chart.
