# Plan 01: BackendTrait with Echo

## Context

Both frontend echo endpoints currently return unconditional success without probing the backend:
- DIMSE SCP answers C-ECHO directly, bypassing the `Backend` entirely (`handler.rs:408-417`)
- DICOMWeb HTTP `/health` returns a hardcoded `{"status": "ok"}` (`handlers.rs:16-26`)

This means a C-ECHO or `/health` succeeds even when the downstream PACS or archive is down.

Additionally, all backend dispatch is hardwired match arms in every handler — there is no shared interface. This plan introduces a `BackendTrait` with a single `echo()` method, implements it for all three backends using existing SCU/client code, and wires both frontend echo endpoints to call it. This establishes the trait pattern as a foundation for **Plan 02** (data operations + DIMSE-to-DIMSE).

## Scope

- **In scope**: `BackendTrait` definition, `echo()` implementations for all three backends, wiring both frontends
- **Out of scope**: Migrating data-operation handlers (C-FIND/C-GET/etc.) to the trait — see Plan 02

---

## Step 1 — Add `ping()` to ArchiveStore

**File:** `src/archive/store.rs`

Add a public blocking method. All existing `ArchiveStore` methods require `block_in_place`; callers must do the same.

```rust
pub fn ping(&self) -> Result<()> {
    let conn = self.db.lock().map_err(|_| anyhow!("archive DB mutex poisoned"))?;
    conn.execute("SELECT 1", [])?;
    Ok(())
}
```

---

## Step 2 — Store `DicomWebConfig` in `Backend::DicomWeb`

**File:** `src/backend.rs`

`DicomWebConfig` is consumed at construction and not retained. The existing `echo_dicomweb()` function requires it. Add a `config` field to the variant:

```rust
DicomWeb {
    config: Arc<DicomWebConfig>,   // ← new
    qido: Arc<QidoClient>,
    wado: Arc<WadoClient>,
    stow: Arc<StowClient>,
},
```

**File:** `src/main.rs` — update `build_scp_backend()`:

```rust
Backend::DicomWeb {
    config: Arc::new(dw.clone()),
    qido: Arc::new(QidoClient::new(dw)),
    ...
}
```

---

## Step 3 — Define `BackendTrait` and implement for `Backend`

**File:** `src/backend.rs`

```rust
pub trait BackendTrait: Send + Sync {
    async fn echo(&self) -> Result<()>;
}

impl BackendTrait for Backend {
    async fn echo(&self) -> Result<()> {
        match self {
            Backend::DicomWeb { config, .. } => {
                echo_dicomweb(config).await?;
                Ok(())
            }
            Backend::Dimse { config, semaphore } => {
                let _permit = semaphore.acquire().await?;
                let cfg = Arc::clone(config);
                tokio::task::spawn_blocking(move || {
                    let mut assoc = establish_association_echo(&cfg)?;
                    execute_cecho(&mut assoc, 1)?;
                    assoc.abort()
                })
                .await??;
                Ok(())
            }
            Backend::LocalArchive(store) => {
                let store = Arc::clone(store);
                tokio::task::spawn_blocking(move || store.ping()).await??;
                Ok(())
            }
        }
    }
}
```

Imports to add: `echo_dicomweb` from `crate::dicomweb::client::echo`, `establish_association_echo` and `execute_cecho` from `crate::dimse::scu`.

> **Note on `dyn BackendTrait`:** Native `async fn` in traits is not object-safe, so `Arc<dyn BackendTrait>` requires returning `Pin<Box<dyn Future<...>>>` instead. `AppState` keeps `Arc<Backend>` for now; switching to dynamic dispatch is a future step if needed.

---

## Step 4 — Update `build_cecho_rsp_command` to accept a status

**File:** `src/dimse/mod.rs`

Change signature from:
```rust
pub fn build_cecho_rsp_command(sop_class: &str, msg_id: u16) -> Vec<u8>
```
to:
```rust
pub fn build_cecho_rsp_command(sop_class: &str, msg_id: u16, status: u16) -> Vec<u8>
```

Replace the hardcoded `STATUS_SUCCESS` encoding with the `status` parameter. Add `STATUS_FAILURE: u16 = 0x0110` constant if not already present.

---

## Step 5 — Wire DIMSE SCP C-ECHO to backend echo

**File:** `src/dimse/scp/handler.rs`

Make `handle_cecho` async and backend-aware:

```rust
async fn handle_cecho<S>(
    assoc: &mut ServerAssociation<S>,
    cmd: &DimseCommand,
    ctx_id: u8,
    backend: &Backend,
) -> Result<()>
where ...
{
    let status = match backend.echo().await {
        Ok(_) => STATUS_SUCCESS,
        Err(e) => {
            warn!(error = %e, "Backend echo failed for C-ECHO");
            STATUS_FAILURE
        }
    };
    let rsp = build_cecho_rsp_command(&cmd.affected_sop_class, cmd.message_id, status);
    send_command(assoc, ctx_id, rsp)?;
    info!(msg_id = cmd.message_id, status, "C-ECHO-RSP sent");
    Ok(())
}
```

Update the `AssocMessage::CEcho` arm in the message loop to pass `backend` and `.await`.

---

## Step 6 — Wire DICOMWeb `/health` to backend echo

**File:** `src/dicomweb/server/http/handlers.rs`

```rust
pub async fn get_health(State(state): State<Arc<AppState>>) -> Response {
    info!("Health: Get health state");
    match state.backend.echo().await {
        Ok(_) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/dicom+json")],
            Json(serde_json::json!({ "status": "ok" })),
        ).into_response(),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CONTENT_TYPE, "application/dicom+json")],
            Json(serde_json::json!({ "status": "error", "detail": e.to_string() })),
        ).into_response(),
    }
}
```

Note: `State(_state)` → `State(state)` (remove underscore to use the binding).

---

## Critical files

| File | Change |
|---|---|
| `src/backend.rs` | Add `BackendTrait`, `config` field to `DicomWeb` variant, `impl BackendTrait for Backend` |
| `src/archive/store.rs` | Add `ping()` |
| `src/dimse/mod.rs` | Add `status` param to `build_cecho_rsp_command`, add `STATUS_FAILURE` const |
| `src/dimse/scp/handler.rs` | Make `handle_cecho` async + backend-aware, update call site |
| `src/dicomweb/server/http/handlers.rs` | Call `backend.echo()`, return 200/503 |
| `src/main.rs` | Populate `config` field in `Backend::DicomWeb` |

## Existing code to reuse

| Symbol | Location | Notes |
|---|---|---|
| `echo_dicomweb()` | `src/dicomweb/client/echo.rs` | async, takes `&DicomWebConfig` |
| `execute_cecho()` | `src/dimse/scu/echo.rs` | sync, currently unused |
| `establish_association_echo()` | `src/dimse/scu/client.rs:292` | sync, negotiates Verification SOP class |

## Verification

1. `cargo build` — no errors
2. Gateway with DICOMWeb backend: `curl /health` → 200 (backend up), 503 (backend unreachable)
3. Gateway with DIMSE backend: send C-ECHO → `STATUS_SUCCESS` (backend up), failure status (PACS unreachable)
4. Gateway with LocalArchive: `curl /health` → 200 (normal), 503 (DB unavailable)
5. Config GUI "Test connection" button unaffected (uses `src/bin/config_gui/echo.rs`, separate path)
