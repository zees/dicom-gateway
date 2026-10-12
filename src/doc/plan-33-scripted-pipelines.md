# Plan 33 — Scripted pipelines on dedicated AE titles

> *Status: first written 2026-10-08 with two use cases built into the gateway; revised the same day to a scripting interface, because the use cases reflect internal processes and do not belong in the published code. Built 2026-10-08 (alpha): all phases. Unit tests for the dataset API, the engine limits, the hooks and state primitives, both example scripts, the config and the editor round trip, and an SCP test that runs a script over a real association and checks that another AE title is unaffected. The engine was also exercised with site scripts and synthetic data through `pipeline-test`. Not yet tried against a real PACS or a DICOMweb backend.*

## Motivation

Sites need instances adjusted on their way to a target, and sometimes instances created from what arrives:

- a target requires attributes the senders do not fill in (Institution Name, Accession Number, Referring Physician);
- local conventions (a marker in the Series Description, a private tag);
- an instance that has to be derived from others and sent along.

What exactly is done is site-specific, and part of it reflects internal processes. The gateway is published as open source, so the behaviour cannot be built into it. The gateway provides the mechanism; the behaviour lives in scripts next to the site's configuration.

Normal traffic must not be affected: an instance sent to the gateway's usual AE title passes through exactly as before.

## Decisions (2026-10-08)

| Topic | Decision |
|---|---|
| Model | **Pipe-through.** Instances are forwarded to the backend as today; a script may change them first, and may create instances that go to the same backend |
| Trigger | **Called AE title.** Each pipeline has its own AE title; every other called AE title behaves as today |
| Behaviour | **A Rhai script per pipeline**, outside the repository; the repository ships the engine and neutral examples |
| Examples | `pipelines/examples/` (published); `pipelines/internal/` is ignored by git for a site's own scripts |
| Frontend | **DIMSE SCP only** for now; STOW-RS later |
| Backend | **Any backend**, since everything goes through `BackendTrait` |
| Configuration | `[[frontend.scp.pipelines]]` in the TOML file, and a Pipelines tab in the browser editor (added later the same day) |
| Parameters | Declared by the script in `fn parameters()`; undeclared or invalid values are logged as a warning at startup, and the gateway starts anyway |
| Status | **Alpha**: the script API may change |

## Why Rhai

| Option | For | Against |
|---|---|---|
| **Rhai** (chosen) | Pure Rust, no C toolchain on any build target; sandboxed by default; limits on operations, call depth and sizes built in; syntax close to JS/Rust | Less widely known |
| Lua (mlua) | Known from Orthanc | Builds Lua from C; sandboxing needs care |
| External process (Python + pydicom) | Most familiar to DICOM people | An interpreter on every machine, a process protocol, slower, errors across a process boundary |
| JavaScript / WASM | Familiar / strongly sandboxed | Much heavier dependencies for an alpha |

## Configuration

```toml
[[frontend.scp.pipelines]]
ae_title = "FILL-IN"
script   = "pipelines/add_missing_attributes.rhai"   # relative to the config file
files    = "pipelines/files"                         # optional: the only folder load() may read
[frontend.scp.pipelines.params]                      # optional: ctx.params, as written
defaults = { InstitutionName = "Example Hospital" }
```

`validate` refuses: a pipeline AE title equal to `[frontend.scp] ae_title` or used twice, one that is not a valid AE title, a `script` that is not a file, a `files` that is not a folder, and pipelines without the DIMSE SCP. The scripts are compiled when the SCP starts; a script that does not compile, or defines no hook, or a hook with the wrong number of parameters, stops the SCP.

## Architecture

### Routing and hooks

The SCP accepts any called AE title (`GatewayAccessControl` ignores it), so routing needs no change to negotiation. Once the association is up, `run_association` looks up the called AE title in the `PipelineRegistry`; no match means the association runs exactly as before.

A pipeline is a hook beside the backend, not a `Backend` arm: the frontends take the `Backend` enum, which C-GET, C-MOVE and SEND-RS share, and a wrapping arm would apply to retrieves too. The SCP calls:

| Hook | Where | Effect |
|---|---|---|
| `on_receive(ctx, ds)` | C-STORE, before `backend.store` | returns the dataset to forward instead, or nothing; an error fails the C-STORE (`C000`); SOP Class/Instance UID must not change; no `emit` |
| `on_stored(ctx, ds)` | after the C-STORE-RSP was sent | may `emit`, `assoc_push`, `collect`, `mark` |
| `on_association_closed(ctx)` | when the handler is left (a drop guard: release, abort, idle timeout) | may `emit`, read `assoc_items` |
| `on_settled(ctx, key, items)` | a task per pipeline, once a `collect` key was quiet | may `emit` |

`on_receive` and `on_stored` run inline (`block_in_place`), so the hooks of one association run in order and `on_association_closed` (in `spawn_blocking`) sees everything pushed. Emitted instances go to one queue per pipeline and are stored with `store_batch` in order; failures are logged and never touch a C-STORE status. Stored ones appear in the Transfers view as incoming, peer `<AE title> (generated)`, and produce the change-feed / FHIR events of any stored instance.

### Script API

- `Dataset`: `get`/`get_int`/`get_float`, `set` (VR from the element or the dictionary), `set_vr`, `has`, `remove`, `items`/`set_items` (arrays of datasets), `tags`, `is_sequence`, `copy_from`, `copy_group`, `remove_group`, `sop_class`, `sop_instance_uid`, `transfer_syntax`. Tags by keyword or number. A received instance is decoded only when the script looks past its UIDs, and forwarded byte for byte if unchanged. Copies share the decoded object until changed (`Arc::make_mut`).
- `ctx`: `ae_title`, `calling_aet`, `params`, `emit`, `assoc_push`/`assoc_items`, `collect`, `mark`/`is_marked`.
- Functions: `new_dataset`, `load` (from `files` only), `derived_uid` (`2.25.` + 128 bits of SHA-256 over the parts, so regenerating from the same input gives the same UIDs), `now_date`, `now_time`, `log_info`, `log_warn`, `print`.

### Limits

No module resolver (no `import`), no `eval`, no file access except `load()`, 50 million operations per hook call, bounded call depth and string/array/map sizes, at most 10,000 `collect` keys and 100,000 values per `mark` set. `collect` and `mark` live in memory and are lost on restart.

### Offline runner

`dicom-gateway --config <file> pipeline-test --ae <AE> --out <dir> <files or folders…>` runs a configured pipeline over files as one association, then `on_association_closed`, then `on_settled` for every key without waiting. Changed instances go to `<dir>/forwarded/`, emitted ones to `<dir>/generated/`. The emitter has a second variant that collects instead of storing, which the unit tests use too.

### Module layout

| Module | Role |
|---|---|
| `src/pipeline/mod.rs` | `PipelineRegistry`, `Pipeline` (hook entry points), `ClosedGuard`, the emitter, the offline runner |
| `src/pipeline/script.rs` | The engine and its limits, `ctx`, per-association lists, `collect`, `mark`, helpers |
| `src/pipeline/dataset.rs` | `Dataset` and its methods, tag parsing, value conversion, encoding |

## Parameters and the browser editor (added 2026-10-08)

**Declaration.** A script may define `fn parameters()` returning a map of name → `#{ type, default_value, required, label, help, min, max }`, with types `string`, `int`, `float`, `bool`, `file`, `list`, `map`. It is plain Rhai, so no second parser is needed, it compiles and fails like the rest of the script, and it cannot drift from a separate format. It is called once at compile time. (`default` is reserved in Rhai, hence `default_value`.) Implemented in `src/pipeline/params.rs`.

**Checking.** `Script::parameters` checks `params` against the declaration: unknown names, wrong types, `min`/`max`, missing required values, and `file` values that do not name a file in the `files` folder; every problem is reported at once. Defaults are filled in, so `ctx.params` is complete. First decided: a problem refuses the configuration. Revised the same day: a problem is logged at `warn` with the pipeline and the gateway starts anyway, because an instance that does not start cannot be repaired from the browser editor, and a `file` parameter's file may only be put in place after the configuration. A value of the wrong type gives way to the default; everything else is passed on as configured, and a hook that depends on it fails when it runs. A script without a declaration gets `params` unchecked.

**Editor.** A Pipelines sub-tab under Frontend with one card per pipeline (AE title, script, files folder, Browse) and add/remove, like the C-MOVE destinations. The page compiles each script it shows (`pipeline::inspect`) and renders a field per declared parameter, named `pipeline.<row>.param.<kind>.<name>` so the form can be read back without the declaration; a checkbox carries a marker, since an unticked one is not posted. A script without a declaration, or that does not compile, gets a TOML text area. Changing the script or files field reloads the card ("Load parameters", pressed by the page on change). Save runs the library's `ConfigDraft::check` and then `pipeline::check_all` on the rendered configuration, because the engine lives in the service binary; it refuses scripts that do not compile, while parameter problems are only shown on the card. The picker's roots include each pipeline's script and files folder; a file parameter is stored relative to the files folder.

**Draft.** `PipelineEdit { ae_title, script, files, params }` with `params` as TOML text; written as `[[frontend.scp.pipelines]]` with the params tables built fresh (so they land under their pipeline) and marked implicit (no empty header before a sub-table).

## Phases

1. Config, validation, path resolution, routing by called AE title, the hooks in the SCP.
2. Engine: `Dataset`, `ctx`, state primitives, limits.
3. Emitter (backend queue / collecting) and the offline runner (`pipeline-test`).
4. Examples in `pipelines/examples/`; `pipelines/internal/` in `.gitignore`.
5. Docs: manual chapter *Pipelines* (script reference), use case 7 (fixing up instances on the way to a target), configuration reference, DCS 5.2.5.2 and 6.2.5, ADR-23, STRIDE entry, sample `config.toml`.

## Verification

1. A C-STORE to the gateway's usual AE title is forwarded unchanged, no hook runs (SCP test).
2. A C-STORE to a pipeline AE title: `on_receive` changes it, `on_association_closed` and `on_settled` emit, all reach the backend in order (SCP test).
3. Both examples over sample files: the suffix is appended once; only missing attributes are filled in (unit tests).
4. `on_receive` changing the SOP Instance UID or calling `emit` fails that instance (unit test).
5. A script with an endless loop is stopped; `import` and `eval` are refused; `load` cannot leave its folder (unit tests).
6. `pipeline-test` with a site script over sample files writes the expected instances.
7. Against a real target: a fixed-up instance is accepted where the original was refused. *Not yet done.*

Added with the editor: unit tests for declarations, checking, form text conversion, the form's reading of typed fields, the draft round trip with nested params, and the page's cards; checked live on a scratch instance (cards render, a misspelled parameter is refused with the file unchanged, a typed field saves and the instance restarts with it).

## Open points

- STOW-RS frontend: the same hooks in `store_stream`.
- A query function (does an instance already exist at the backend?), for scripts that should not rely on in-memory state.
- Persisting `collect` and `mark` across restarts, if a script needs it.
