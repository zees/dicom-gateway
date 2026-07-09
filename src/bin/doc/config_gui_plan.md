# Plan: Standalone egui Config GUI (`dicom-gateway-config`)

## Context

The dicom-gateway already has a file-watcher (`spawn_config_watcher` in `src/main.rs`) that polls `config.toml` every 2 s, detects mtime changes, and restarts itself via `exec()`. The goal is a companion desktop app that lets the user edit `config.toml` through a form-based GUI and saves back to disk — the gateway picks up the change automatically.

No HTTP API, no WASM. The GUI is a separate binary in the same Cargo workspace, sharing the existing `src/config.rs` module for reading/validating, and using `toml_edit` for comment-preserving round-trip writes.

---

## New dependencies (add to `Cargo.toml`)

```toml
[[bin]]
name = "dicom-gateway-config"
path = "src/bin/config_gui.rs"

[dependencies]
# (existing deps unchanged)
eframe = { version = "0.29", default-features = false, features = ["default_fonts", "glow"] }
egui = "0.29"        # pulled transitively by eframe, but explicit is cleaner
toml_edit = "0.22"   # round-trip TOML writes that preserve comments
rfd = "0.15"         # native file-picker dialog (for directory/cert path fields)
```

> Version note: `eframe 0.29` / `egui 0.29` match the ratatui-crossterm era already in the project. Check `crates.io` for the latest `0.29.x` patch. `rfd` is optional — if it adds too many dependencies, replace with a plain text input for file paths.

---

## Critical files

| File | Action |
|---|---|
| `Cargo.toml` | Add `[[bin]]` + 3–4 new deps |
| `src/bin/config_gui.rs` | Create — entire GUI binary |
| `src/config.rs` | Read-only — reuse `Config`, all section structs, `validate()` |

No changes to any existing gateway source files.

---

## Implementation plan

### 1. Add the `[[bin]]` entry and deps to `Cargo.toml`

Insert after the existing `[[bin]]` block. Add `eframe`, `egui`, `toml_edit`, `rfd` to `[dependencies]`.

### 2. Create `src/bin/config_gui.rs`

#### 2a. App struct

```rust
struct ConfigApp {
    config_path: PathBuf,
    // Editable mirror of config.toml — all fields as Strings for text inputs,
    // enums as index, booleans as bool, Vec as Vec<EditableRow>.
    scp: ScpEdit,
    frontend: FrontendEdit,
    backend: BackendEdit,
    dicomweb_backend: DicomWebEdit,       // shown only when backend == DicomWeb
    archive: ArchiveEdit,                 // shown only when backend == Archive
    dimse_client: DimseClientEdit,        // shown only when backend == Dimse
    move_destinations: Vec<MoveDestEdit>, // list with add/remove buttons
    log: LogEdit,
    // UI state
    status: Option<String>,   // last save result / validation error
    dirty: bool,
}
```

All "Edit" structs hold `String` for every field (text inputs). Enum fields are `usize` indices into a `&'static [&'static str]` slice displayed in a `egui::ComboBox`.

#### 2b. Load on startup

```rust
fn load(path: &PathBuf) -> Result<ConfigApp, String> {
    let text = std::fs::read_to_string(path)...;
    let cfg: config::Config = toml::from_str(&text)...;
    // convert each field to String / bool / index
    Ok(ConfigApp { ... })
}
```

Call `config::validate()` after parsing to surface existing errors at open time.

#### 2c. `eframe::App::update` — layout

Use a `egui::ScrollArea` wrapping a single vertical layout. Sections separated by collapsing headers (`egui::CollapsingHeader`) or `ui.separator()`:

1. **File path bar** — path display + "Open…" button (rfd file picker) + "Reload" button
2. **[scp]** — AE Title, Host, Port, Max PDU, Max Associations (all text/number inputs)
3. **[frontend]** — Mode `ComboBox` (Dimse / DicomWeb / Both); conditional:
   - If DicomWeb or Both → Bind Address field
   - TLS cert path + TLS key path (optional, shown always with "optional" label)
4. **[backend]** — Mode `ComboBox` (Archive / DicomWeb / Dimse); conditional:
   - Archive → Dir path (text + "Browse…" button), Accept Any AET toggle, Allowed Callers list (ip/aet pairs, add/remove)
   - DicomWeb → Base URL field
   - Dimse → full `[dimse_client]` sub-form (host, port, calling AET, called AET, max connections, retrieve method ComboBox (CGet/CMove), optional move_aet, move_port, TLS fields)
5. **[[move_destinations]]** — table rows (AE Title, Host, Port, optional TLS fields) with "Add" / "✕" remove per row
6. **[log]** — Level `ComboBox` (trace/debug/info/warn/error), optional file path
7. **Bottom bar** — "Save" button (primary), status label

#### 2d. Save logic

```rust
fn save(&mut self) {
    // 1. Convert Edit structs → config::Config, call config::validate()
    // 2. If invalid → set self.status = Some(err.to_string()); return
    // 3. Load original file with toml_edit::DocumentMut::from_str (preserves comments)
    // 4. Walk the DocumentMut, updating values that differ from the loaded doc
    //    (use toml_edit's table/value setters — avoids clobbering comments)
    // 5. std::fs::write(path, doc.to_string())
    // 6. self.dirty = false; self.status = Some("Saved".into())
}
```

For fields that are absent from the original TOML but now set, insert them. For optional fields cleared to empty string, remove the key from the document.

#### 2e. `main()`

```rust
fn main() {
    let path = std::env::args().nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("config.toml"));

    let app = ConfigApp::load_or_default(path);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("dicom-gateway config")
            .with_inner_size([700.0, 900.0]),
        ..Default::default()
    };
    eframe::run_native("dicom-gateway config", options, Box::new(|_cc| Ok(Box::new(app)))).unwrap();
}
```

---

## Workflow with the running gateway

1. User edits config in the GUI and clicks **Save** → `config.toml` written to disk.
2. Gateway's `spawn_config_watcher` detects the mtime change within 2 s.
3. Gateway calls `restart_process()` → seamless restart with new config.
4. No IPC, no signals needed.

---

## Validation

### Build
```bash
cargo build --bin dicom-gateway-config
```

### Run
```bash
./target/debug/dicom-gateway-config config.toml
# or without argument — defaults to ./config.toml
./target/debug/dicom-gateway-config
```

### End-to-end test
1. Start `dicom-gateway` (it will log "Config file changed — restarting" when config is saved).
2. Open `dicom-gateway-config` pointing at the same `config.toml`.
3. Change the SCP AE title, click Save.
4. Within ~2 s observe the gateway log the restart message and come back up with the new AE title.
5. Reopen the GUI, verify the new value is shown.

### Validation error path
1. Set backend mode to Dimse but leave dimse_client fields blank → Save should show the `config::validate()` error inline without writing the file.

---

## Key constraints / decisions

- **No changes to gateway source** — only `Cargo.toml` and the new `src/bin/config_gui.rs`.
- **`toml_edit`** is mandatory for round-trip; plain `toml::to_string` would wipe comments.
- **`rfd`** provides native file-picker; if it's too heavy, replace Browse buttons with plain text inputs — the feature is purely convenience.
- The GUI does **not** restart the gateway itself; it relies on the gateway's own watcher.
- All Edit structs use `String` fields to keep input handling simple; convert to typed values only at save time.
