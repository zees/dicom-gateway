# Pipelines

A pipeline is an extra AE title on the DIMSE SCP whose instances run through a script on their way to the backend. The script can change an instance before it is forwarded, and it can create new instances that are stored to the same backend. Associations to the gateway's own AE title, or to any AE title that is not a pipeline, are not affected.

Scripts are written in [Rhai](https://rhai.rs/book/), a small scripting language with a syntax close to JavaScript and Rust. The gateway ships the engine and a few [examples](../../pipelines/examples/); what a site does with it lives in its own scripts, next to its configuration.

**Status: alpha.** The hooks and functions below may still change. Pipelines run on the DIMSE frontend only.

---

## Configuring a pipeline

```toml
[[frontend.scp.pipelines]]
ae_title = "FILL-IN"                                   # the called AE title that selects it
script   = "pipelines/add_missing_attributes.rhai"     # relative to this file
files    = "pipelines/files"                           # optional: the only folder load() may read
[frontend.scp.pipelines.params]                        # optional: handed to the script as ctx.params
defaults = { InstitutionName = "Example Hospital" }
```

| Key | Description |
|---|---|
| `ae_title` | Called AE title of the pipeline. Must differ from `[frontend.scp] ae_title` and from every other pipeline. Senders keep host and port and only change the called AE title. |
| `script` | The Rhai script. Compiled when the SCP starts; a script that does not compile, or that defines no hook, stops the SCP. |
| `files` | Folder the script may read DICOM files from with `load()`. Without it, `load()` fails. |
| `params` | A TOML table. The script reads it as `ctx.params` (`ctx.params.defaults.InstitutionName`). Checked against the script's `parameters()`, if it declares them. |

Pipelines can be edited in the configuration file or in the browser editor (Frontend → Pipelines, see below).

---

## Declaring parameters

A script says which parameters it takes with a function `parameters()` that returns a map, one entry per parameter:

```rhai
fn parameters() {
    #{
        suffix: #{ type: "string", default_value: " [via gateway]", label: "Suffix",
                   help: "appended to the Series Description" },
        settle_secs: #{ type: "int", default_value: 60, min: 1, max: 3600 },
        defaults: #{ type: "map", required: true },
    }
}
```

| Key | Meaning |
|---|---|
| `type` | `string`, `int`, `float`, `bool`, `file` (a file name inside the pipeline's `files` folder), `list` (of values), `map` (`key = value`) |
| `default_value` | Used when the configuration does not set the parameter. (`default` is a reserved word in Rhai; a quoted `"default"` key works too.) |
| `required` | `true` if the configuration must set it (and there is no default) |
| `label`, `help` | What the browser editor shows; the label defaults to the name |
| `min`, `max` | Limits for `int` and `float` |

With a declaration:

- **`ctx.params` holds every declared parameter** that is set or has a default, so a script does not need `?? fallback` for those.
- **The configuration is checked when the gateway starts**: a parameter the script does not declare (a misspelling, say), a value of the wrong type, one outside `min`/`max`, a missing required one, or a `file` that does not exist in the `files` folder is logged as a warning naming the pipeline and every problem. The gateway starts anyway, so the configuration can still be repaired in the browser editor, and files can be put in place later. A value of the wrong type is replaced by the default, if there is one; everything else is handed to the script as configured, and a hook that depends on it fails when it runs (for `on_receive`, the C-STORE fails).
- **The browser editor shows a field per parameter.**

A script without `parameters()` gets `params` exactly as written, unchecked.

`parameters()` is called once, when the script is compiled. It must not depend on anything but constants.

---

## Editing pipelines in the browser

The configuration editor has a **Pipelines** tab under Frontend (while the DIMSE frontend is on). Each pipeline is a card with its AE title, script and files folder, and below them its parameters:

- For a script with `parameters()`, one field per parameter, of its type: a text box, a checkbox, a file name with Browse (inside the files folder), or a text area with one value or `key = value` per line. An empty field means the default.
- For a script without a declaration, or one that does not compile, a text area with the `params` table as TOML. A compile error is shown above it.

Choosing another script or files folder reloads the card with that script's parameters; **Load parameters** does the same by hand. A parameter the configuration sets but the script no longer declares is listed and dropped on save. Problems with the parameters as they stand are shown on the card as a warning; they do not stop a save. **Save** refuses a configuration whose scripts do not compile, since that would leave the gateway unable to start.

---

## Hooks

A script defines one or more of these functions. Each is optional.

| Hook | Called | May |
|---|---|---|
| `on_receive(ctx, ds)` | for every C-STORE on the pipeline's AE title, **before** the instance reaches the backend | return the changed `ds` to forward it instead; return nothing to forward the instance unchanged. An error (or `throw`) fails the C-STORE. It may not change the SOP Class or SOP Instance UID, and may not `emit` |
| `on_stored(ctx, ds)` | after the instance was stored and the C-STORE-RSP sent | `emit`, `assoc_push`, `collect`, `mark` |
| `on_association_closed(ctx)` | once the association ended, released or aborted | `emit`, read `assoc_items` |
| `on_settled(ctx, key, items)` | once nothing was `collect`ed under `key` for its quiet period | `emit` |

Hooks of one association run in order: every `on_stored` has finished before `on_association_closed` starts. An error in any hook other than `on_receive` is logged at `warn` and changes nothing the sender sees. What a hook emits is stored to the backend after the hook returns, in the order emitted. Stored instances appear in the Transfers view from `<AE title> (generated)`; a failure to store one is logged.

Emitted instances wait in a queue of at most 64 MiB per pipeline. When the backend falls behind and the queue is full, the hook that emits waits for room: after `on_stored`, the sender's next C-STORE waits with it. A single emit larger than the queue waits until the queue is empty.

**Credentials.** Instances emitted by `on_stored` and `on_association_closed` are stored with the token the sender presented (DICOMweb or DIMSE backend), or the backend's `auth_token` if it presented none. `on_settled` runs after the association is gone, so its instances always use the backend's `auth_token`. If the backend requires a token and has no `auth_token`, those instances are refused; the gateway warns about this at startup.

The time `on_receive` and `on_stored` take shows as **Script** in the [Performance tab](07_performance_tab.md).

---

## `ctx`

| Member | Description |
|---|---|
| `ctx.ae_title` | The pipeline's AE title |
| `ctx.calling_aet` | The sender's AE title (empty in `on_settled`) |
| `ctx.params` | The `params` table |
| `ctx.emit(ds)`, `ctx.emit([ds, …])` | Store new instances to the backend. Each needs SOP Class UID and SOP Instance UID |
| `ctx.assoc_push(name, value)` | Keep `value` in the list `name` for this association |
| `ctx.assoc_items(name)` | That list (empty if nothing was pushed) |
| `ctx.collect(key, value, quiet_secs)` | Keep `value` under `key`, across associations. Once nothing was added to `key` for `quiet_secs` (1 to 86400), `on_settled(ctx, key, items)` gets all of them. Needs an `on_settled` hook |
| `ctx.mark(name, value, secs)` | Remember the text `value` in the set `name` for `secs` |
| `ctx.is_marked(name, value)` | Whether `value` is in the set and not expired |

`collect` and `mark` are held in memory: a restart loses them, including keys still waiting for their quiet period. A restart does wait for `on_association_closed` hooks and for emitted instances still to be stored (see [Automatic restarts](06_operations.md#automatic-restarts)).

---

## `Dataset`

Tags are written as keywords (`"SeriesDescription"`) or numbers (`"(0008,103E)"`, `"0008103E"`).

| Member | Description |
|---|---|
| `ds.sop_class`, `ds.sop_instance_uid` | The UIDs. Reading only these does not decode a received instance, so a hook that skips most instances costs little for them |
| `ds.transfer_syntax` | The transfer syntax it arrived or was loaded in; empty for a new dataset |
| `ds.has(tag)` | Whether the element is present |
| `ds.get(tag)` | The value as text, multiple values separated by `\`; `()` if absent. Fails for sequences and binary data |
| `ds.get_int(tag)`, `ds.get_float(tag)` | The value as a number; `()` if absent |
| `ds.set(tag, value)` | Write a value: text, number, or an array of them for several values. The VR is the element's if present, otherwise the dictionary's |
| `ds.set_vr(tag, vr, value)` | The same with an explicit VR, e.g. for private tags (`ds.set_vr("(0009,0010)", "LO", "MY CREATOR")`) |
| `ds.remove(tag)` | Remove the element; whether it was there |
| `ds.items(tag)` | The items of a sequence, as an array of datasets; empty if absent |
| `ds.set_items(tag, items)` | Write a sequence from an array of datasets |
| `ds.tags()` | Every top-level tag, as `"GGGGEEEE"` |
| `ds.is_sequence(tag)` | Whether the element is a sequence |
| `ds.copy_from(other, tag)` | Copy one element from another dataset; false (and nothing changed) if the other has none |
| `ds.copy_group(other, group)` | Copy every element of a group (`0x0010` for the patient) |
| `ds.remove_group(group)` | Remove every element of a group |

A dataset is a value: `let copy = ds;` and items taken out with `items()` are copies, so a changed item has to be written back with `set_items()`. A function that changes a dataset in place is called in method style and uses `this`:

```rhai
fn stamp(text) { this.set("ImageComments", text); }
// …
ds.stamp("checked");
```

Pixel data is carried along, never read or changed by the script. An emitted dataset is encoded in the transfer syntax it came in or was loaded in, and a new one in Explicit VR Little Endian. A changed instance in `on_receive` keeps its transfer syntax.

---

## Other functions

| Function | Description |
|---|---|
| `new_dataset()` | An empty dataset |
| `load(name)` | A DICOM file from the `files` folder, as a dataset. `name` may name a subfolder, but not leave the folder |
| `derived_uid([part, …])` | `2.25.` followed by 128 bits of a SHA-256 over the parts. The same parts always give the same UID, so an instance generated again from the same input replaces its earlier copy instead of adding one |
| `now_date()`, `now_time()` | Today and now as DA (`YYYYMMDD`) and TM (`HHMMSS`) |
| `log_info(text)`, `log_warn(text)`, `print(text)` | Write to the gateway's log, tagged with the pipeline |

---

## Limits

A script runs inside the gateway, so the engine is restricted:

- No access to files other than `load()` from the `files` folder, no network, no `import` of other scripts, no `eval`.
- One hook call may take at most 50 million operations (a few seconds); an endless loop is stopped there with an error.
- Call depth, string, array and map sizes are bounded.
- `collect` holds at most 10,000 keys (the oldest settles early beyond that), and each `mark` set 100,000 values.

The script is code the gateway executes: treat the script file and the configuration with the same care as the gateway binary.

---

## Trying a script without a network

`pipeline-test` runs a pipeline from a configuration over DICOM files as if they had arrived in one association, then calls `on_association_closed`, then `on_settled` for every collected key without waiting for the quiet periods. Nothing is sent anywhere.

```bash
dicom-gateway --config config.toml pipeline-test --ae FILL-IN --out out/ incoming/
```

Files changed by `on_receive` are written to `out/forwarded/`, emitted instances to `out/generated/`, each named by its SOP Instance UID. Folders are read recursively, in name order. `--calling-aet` sets what `ctx.calling_aet` returns (default `PIPELINE-TEST`).

---

## Examples

In [`pipelines/examples/`](../../pipelines/examples/), both with a `parameters()` declaration:

| Script | What it does |
|---|---|
| [`append_series_description.rhai`](../../pipelines/examples/append_series_description.rhai) | Appends `params.suffix` to the Series Description of every instance, once |
| [`add_missing_attributes.rhai`](../../pipelines/examples/add_missing_attributes.rhai) | Sets each attribute of `params.defaults` that an instance lacks or has empty, for targets that insist on them |

A script that creates instances typically keeps what it needs in `on_stored`, with `ctx.assoc_push` when the instances belong to one association or `ctx.collect` when they may arrive in several, and emits from `on_association_closed` or `on_settled`:

```rhai
fn on_stored(ctx, ds) {
    ctx.collect(ds.get("StudyInstanceUID"), ds.sop_instance_uid, 30);
}

fn on_settled(ctx, study, uids) {
    let note = new_dataset();
    note.set("SOPClassUID", "1.2.840.10008.5.1.4.1.1.7");                 // Secondary Capture
    note.set("SOPInstanceUID", derived_uid([ctx.ae_title, study, "note"]));
    note.set("StudyInstanceUID", study);
    note.set("SeriesInstanceUID", derived_uid([ctx.ae_title, study, "note-series"]));
    note.set("Modality", "OT");
    note.set("SeriesDescription", `${uids.len()} instances received`);
    ctx.emit(note);
}
```
