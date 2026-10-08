/*
 * DICOM Gateway: A DICOM gateway translating DIMSE <-> DICOMWeb
 * Copyright (C) 2026 IHE-RO Tooling Group
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as published by
 * the Free Software Foundation, version 3.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY. See the GNU Affero General Public License
 * for more details (https://www.gnu.org/licenses/).
 */
//! The Rhai side of a pipeline: the engine with its limits, the `ctx`
//! object the hooks get, and the state it keeps between hook calls.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use rhai::module_resolvers::DummyModuleResolver;
use rhai::{Array, Dynamic, Engine, FuncArgs, ImmutableString, Map, Scope, AST};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use super::dataset::{self, Dataset, ScriptResult};
use super::params::{self, ParamSpec};

/// Operations one hook call may take before it is stopped.
const MAX_OPERATIONS: u64 = 50_000_000;
/// `collect` keys held at most; beyond it the oldest settles early.
const MAX_BUCKETS: usize = 10_000;
/// Values held per `mark` set at most; beyond it the oldest is forgotten.
const MAX_MARKS: usize = 100_000;
/// Longest quiet period or mark lifetime a script may ask for.
const MAX_SECS: i64 = 24 * 3600;

pub const HOOKS: [(&str, usize); 4] =
    [("on_receive", 2), ("on_stored", 2), ("on_association_closed", 1), ("on_settled", 3)];

#[derive(Default, Clone, Copy)]
pub struct Hooks {
    pub on_receive: bool,
    pub on_stored: bool,
    pub on_association_closed: bool,
    pub on_settled: bool,
}

/// A compiled script and the engine it runs in.
pub struct Script {
    engine: Engine,
    ast: AST,
    pub hooks: Hooks,
    /// What `fn parameters()` declares; `None` without one.
    pub declared: Option<Vec<ParamSpec>>,
}

impl Script {
    /// Compile `path`. `files` is the only folder `load()` may read.
    pub fn compile(ae_title: &str, path: &Path, files: Option<PathBuf>) -> Result<Self> {
        let mut engine = Engine::new();
        // Nothing outside the script: no `import` of other files, no `eval`.
        engine.set_module_resolver(DummyModuleResolver::new());
        engine.disable_symbol("eval");
        engine.set_max_operations(MAX_OPERATIONS);
        engine.set_max_call_levels(64);
        engine.set_max_expr_depths(128, 64);
        engine.set_max_string_size(16 << 20);
        engine.set_max_array_size(1_000_000);
        engine.set_max_map_size(100_000);
        let (ae, ae2) = (ae_title.to_string(), ae_title.to_string());
        engine.on_print(move |s| info!(pipeline = %ae, "{s}"));
        engine.on_debug(move |s, _, pos| debug!(pipeline = %ae2, %pos, "{s}"));

        dataset::register(&mut engine);
        register_ctx(&mut engine);
        register_helpers(&mut engine, ae_title, files);

        let ast = engine
            .compile_file(path.to_path_buf())
            .map_err(|e| anyhow!("{}: {e}", path.display()))?;
        let mut hooks = Hooks::default();
        let mut declares = false;
        for f in ast.iter_functions() {
            if f.name == "parameters" {
                if !f.params.is_empty() {
                    bail!("{}: parameters() takes no parameters", path.display());
                }
                declares = true;
                continue;
            }
            let Some((_, arity)) = HOOKS.iter().find(|(name, _)| *name == f.name) else { continue };
            if f.params.len() != *arity {
                bail!("{}: {} takes {arity} parameter(s), not {}", path.display(), f.name, f.params.len());
            }
            match f.name {
                "on_receive" => hooks.on_receive = true,
                "on_stored" => hooks.on_stored = true,
                "on_association_closed" => hooks.on_association_closed = true,
                _ => hooks.on_settled = true,
            }
        }
        if !(hooks.on_receive || hooks.on_stored || hooks.on_association_closed || hooks.on_settled) {
            bail!("{}: defines none of on_receive, on_stored, on_association_closed, on_settled", path.display());
        }
        let mut script = Self { engine, ast, hooks, declared: None };
        if declares {
            let declared = script.call("parameters", ())?;
            script.declared = Some(params::specs_from(declared).map_err(|e| anyhow!("{}: {e}", path.display()))?);
        }
        Ok(script)
    }

    /// The parameters a hook sees, and what is wrong with them: checked
    /// against the declaration with defaults filled in; as given, without
    /// problems, when the script declares none.
    pub fn parameters(&self, given: &toml::Table, files: Option<&Path>) -> params::Checked {
        match &self.declared {
            None => params::Checked { params: given.clone(), problems: Vec::new() },
            Some(specs) => params::effective(specs, given, files),
        }
    }

    pub fn call(&self, hook: &str, args: impl FuncArgs) -> Result<Dynamic> {
        self.engine
            .call_fn::<Dynamic>(&mut Scope::new(), &self.ast, hook, args)
            .map_err(|e| anyhow!("{hook}: {e}"))
    }
}

// ── State kept between hook calls ─────────────────────────────────────────────

struct Bucket {
    items: Array,
    first: Instant,
    deadline: Instant,
}

#[derive(Default)]
struct State {
    /// `assoc_push` lists, per association.
    assoc: HashMap<u64, HashMap<String, Array>>,
    /// `collect` keys waiting for their quiet period to end.
    buckets: HashMap<String, Bucket>,
    /// `mark` sets: value → when it expires.
    marks: HashMap<String, HashMap<String, Instant>>,
}

/// What every hook call of one pipeline shares.
pub struct Shared {
    pub ae_title: String,
    params: Map,
    can_settle: bool,
    state: Mutex<State>,
    wake: Notify,
}

impl Shared {
    pub fn new(ae_title: &str, params: &toml::Table, can_settle: bool) -> Self {
        Self {
            ae_title: ae_title.to_string(),
            params: params.iter().map(|(k, v)| (k.into(), toml_value(v))).collect(),
            can_settle,
            state: Mutex::default(),
            wake: Notify::new(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Forget what was pushed for an association.
    pub fn drop_association(&self, assoc_id: u64) {
        self.state().assoc.remove(&assoc_id);
    }

    /// Wait until a `collect` key is due, and take it.
    pub async fn next_settled(&self) -> (String, Array) {
        loop {
            let next = self.state().buckets.values().map(|b| b.deadline).min();
            match next {
                None => self.wake.notified().await,
                Some(deadline) => tokio::select! {
                    _ = tokio::time::sleep_until(deadline) => {}
                    _ = self.wake.notified() => continue,
                },
            }
            if let Some(due) = self.take_due(Instant::now()).into_iter().next() {
                // Further due keys are found on the next turn at once.
                return due;
            }
        }
    }

    /// Every key due at `now` (all of them for `None`).
    pub fn take_due(&self, now: impl Into<Option<Instant>>) -> Vec<(String, Array)> {
        let now = now.into();
        let mut state = self.state();
        let mut due: Vec<(String, Instant)> = state
            .buckets
            .iter()
            .filter(|(_, b)| now.is_none_or(|now| b.deadline <= now))
            .map(|(k, b)| (k.clone(), b.first))
            .collect();
        due.sort_by_key(|(_, first)| *first);
        due.into_iter()
            .filter_map(|(key, _)| state.buckets.remove(&key).map(|b| (key, b.items)))
            .collect()
    }
}

fn toml_value(v: &toml::Value) -> Dynamic {
    match v {
        toml::Value::String(s) => s.clone().into(),
        toml::Value::Integer(i) => (*i).into(),
        toml::Value::Float(f) => (*f).into(),
        toml::Value::Boolean(b) => (*b).into(),
        toml::Value::Datetime(d) => d.to_string().into(),
        toml::Value::Array(a) => Dynamic::from_array(a.iter().map(toml_value).collect()),
        toml::Value::Table(t) => Dynamic::from_map(t.iter().map(|(k, v)| (k.into(), toml_value(v))).collect::<Map>()),
    }
}

// ── ctx ───────────────────────────────────────────────────────────────────────

/// The `ctx` a hook gets: where it runs, and what it may do there.
#[derive(Clone)]
pub struct Ctx {
    shared: Arc<Shared>,
    /// `None` in `on_settled`, which belongs to no association.
    assoc_id: Option<u64>,
    calling_aet: String,
    can_emit: bool,
    emitted: Arc<Mutex<Vec<Dataset>>>,
}

impl Ctx {
    pub fn new(shared: &Arc<Shared>, assoc_id: Option<u64>, calling_aet: &str, can_emit: bool) -> Self {
        Self {
            shared: Arc::clone(shared),
            assoc_id,
            calling_aet: calling_aet.to_string(),
            can_emit,
            emitted: Arc::default(),
        }
    }

    /// What the hook asked to send, in order.
    pub fn take_emitted(&self) -> Vec<Dataset> {
        std::mem::take(&mut *self.emitted.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn emit(&mut self, ds: Dataset) -> ScriptResult<()> {
        if !self.can_emit {
            return Err("emit() is not available in on_receive: return the changed dataset instead".into());
        }
        self.emitted.lock().unwrap_or_else(|e| e.into_inner()).push(ds);
        Ok(())
    }

    fn assoc_id(&self) -> ScriptResult<u64> {
        self.assoc_id.ok_or_else(|| "no association in on_settled".into())
    }
}

fn secs(secs: i64) -> ScriptResult<Duration> {
    if !(1..=MAX_SECS).contains(&secs) {
        return Err(format!("seconds must be between 1 and {MAX_SECS}, not {secs}").into());
    }
    Ok(Duration::from_secs(secs as u64))
}

fn register_ctx(engine: &mut Engine) {
    engine.register_type_with_name::<Ctx>("Ctx");
    engine.register_get("ae_title", |c: &mut Ctx| c.shared.ae_title.clone());
    engine.register_get("calling_aet", |c: &mut Ctx| c.calling_aet.clone());
    engine.register_get("params", |c: &mut Ctx| c.shared.params.clone());

    engine.register_fn("emit", |c: &mut Ctx, ds: Dataset| c.emit(ds));
    engine.register_fn("emit", |c: &mut Ctx, list: Array| -> ScriptResult<()> {
        for item in list {
            let ds = item.try_cast::<Dataset>().ok_or("emit() takes a dataset or an array of datasets")?;
            c.emit(ds)?;
        }
        Ok(())
    });

    // Per-association lists, gone when the association is.
    engine.register_fn("assoc_push", |c: &mut Ctx, name: ImmutableString, value: Dynamic| -> ScriptResult<()> {
        let id = c.assoc_id()?;
        c.shared.state().assoc.entry(id).or_default().entry(name.to_string()).or_default().push(value);
        Ok(())
    });
    engine.register_fn("assoc_items", |c: &mut Ctx, name: ImmutableString| -> ScriptResult<Array> {
        let id = c.assoc_id()?;
        Ok(c.shared.state().assoc.get(&id).and_then(|m| m.get(name.as_str())).cloned().unwrap_or_default())
    });

    // Hold `value` under `key`; once nothing was added to the key for
    // `quiet_secs`, on_settled gets all of them.
    engine.register_fn("collect", |c: &mut Ctx, key: ImmutableString, value: Dynamic, quiet_secs: i64| -> ScriptResult<()> {
        if !c.shared.can_settle {
            return Err("collect() needs an on_settled(ctx, key, items) hook".into());
        }
        let now = Instant::now();
        let deadline = now + secs(quiet_secs)?;
        {
            let mut state = c.shared.state();
            let bucket = state.buckets.entry(key.to_string()).or_insert_with(|| Bucket {
                items: Array::new(),
                first: now,
                deadline,
            });
            bucket.items.push(value);
            bucket.deadline = deadline;
            if state.buckets.len() > MAX_BUCKETS
                && let Some(oldest) = state.buckets.values_mut().min_by_key(|b| b.first)
            {
                oldest.deadline = now;
            }
        }
        c.shared.wake.notify_one();
        Ok(())
    });

    // Remember `value` in the set `name` for `secs`.
    engine.register_fn("mark", |c: &mut Ctx, name: ImmutableString, value: ImmutableString, lifetime: i64| -> ScriptResult<()> {
        let now = Instant::now();
        let expires = now + secs(lifetime)?;
        let mut state = c.shared.state();
        let set = state.marks.entry(name.to_string()).or_default();
        if set.len() >= MAX_MARKS {
            set.retain(|_, e| *e > now);
            if set.len() >= MAX_MARKS
                && let Some(oldest) = set.iter().min_by_key(|(_, e)| **e).map(|(k, _)| k.clone())
            {
                set.remove(&oldest);
            }
        }
        set.insert(value.to_string(), expires);
        Ok(())
    });
    engine.register_fn("is_marked", |c: &mut Ctx, name: ImmutableString, value: ImmutableString| -> bool {
        let now = Instant::now();
        c.shared.state().marks.get(name.as_str()).and_then(|s| s.get(value.as_str())).is_some_and(|e| *e > now)
    });
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// `2.25.<first 128 bits of SHA-256 over the parts>`: the same parts always
/// give the same UID.
pub fn derived_uid(parts: &[String]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0u8]);
    }
    let digest = hasher.finalize();
    let mut head = [0u8; 16];
    head.copy_from_slice(&digest[..16]);
    format!("2.25.{}", u128::from_be_bytes(head))
}

/// `name` inside `dir`, refusing anything that would leave it.
pub fn file_in(dir: &Path, name: &str) -> Result<PathBuf> {
    let relative = Path::new(name);
    if relative.components().any(|c| !matches!(c, Component::Normal(_))) {
        bail!("{name:?} must be a path inside the files folder");
    }
    Ok(dir.join(relative))
}

/// Read a DICOM file from the pipeline's files folder.
pub fn load(dir: Option<&Path>, name: &str) -> Result<Dataset> {
    let dir = dir.context("load() needs a files folder in the pipeline's configuration")?;
    let path = file_in(dir, name)?;
    let file = dicom_object::open_file(&path).with_context(|| format!("cannot read {}", path.display()))?;
    let ts = file.meta().transfer_syntax().trim_end_matches('\0').to_string();
    Ok(Dataset::from_object(file.into_inner(), Some(ts)))
}

fn register_helpers(engine: &mut Engine, ae_title: &str, files: Option<PathBuf>) {
    engine.register_fn("derived_uid", |parts: Array| -> ScriptResult<String> {
        let parts: Vec<String> = parts.into_iter().map(|p| p.to_string()).collect();
        if parts.is_empty() {
            return Err("derived_uid() needs at least one part".into());
        }
        Ok(derived_uid(&parts))
    });
    engine.register_fn("now_date", || chrono::Local::now().format("%Y%m%d").to_string());
    engine.register_fn("now_time", || chrono::Local::now().format("%H%M%S").to_string());
    engine.register_fn("load", move |name: &str| -> ScriptResult<Dataset> {
        load(files.as_deref(), name).map_err(|e| e.to_string().into())
    });
    let ae = ae_title.to_string();
    engine.register_fn("log_info", move |s: &str| info!(pipeline = %ae, "{s}"));
    let ae = ae_title.to_string();
    engine.register_fn("log_warn", move |s: &str| warn!(pipeline = %ae, "{s}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile(source: &str) -> Result<Script> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.rhai");
        std::fs::write(&path, source).unwrap();
        Script::compile("TEST", &path, Some(dir.path().to_path_buf()))
    }

    #[test]
    fn a_derived_uid_is_stable_valid_and_depends_on_every_part() {
        let uid = |p: &[&str]| derived_uid(&p.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let a = uid(&["P", "1.2.3", "plan"]);
        assert_eq!(a, uid(&["P", "1.2.3", "plan"]));
        assert_ne!(a, uid(&["P", "1.2.3", "dose"]));
        assert_ne!(a, uid(&["P1", ".2.3", "plan"]), "parts are separated");
        assert!(a.starts_with("2.25.") && a.len() <= 64, "{a}");
    }

    #[test]
    fn the_hooks_a_script_defines_are_found_and_checked() {
        let s = compile("fn on_stored(ctx, ds) {} fn on_settled(ctx, key, items) {}").unwrap();
        assert!(s.hooks.on_stored && s.hooks.on_settled && !s.hooks.on_receive && !s.hooks.on_association_closed);
        let err = compile("fn on_stored(ds) {}").err().unwrap().to_string();
        assert!(err.contains("takes 2 parameter"), "{err}");
        let err = compile("fn helper() {}").err().unwrap().to_string();
        assert!(err.contains("defines none"), "{err}");
        let err = compile("fn on_stored(ctx, ds) { let }").err().unwrap().to_string();
        assert!(err.contains("hooks.rhai"), "{err}");
    }

    #[test]
    fn a_script_can_neither_import_nor_eval_nor_loop_forever() {
        let s = compile(r#"fn on_stored(ctx, ds) { import "other" as o; }"#).unwrap();
        assert!(s.call("on_stored", (0_i64, 0_i64)).is_err());
        assert!(compile(r#"fn on_stored(ctx, ds) { eval("1") }"#).is_err());
        let s = compile("fn on_stored(ctx, ds) { loop {} }").unwrap();
        let err = s.call("on_stored", (0_i64, 0_i64)).unwrap_err().to_string();
        assert!(err.contains("operations"), "{err}");
    }

    #[test]
    fn load_stays_inside_the_files_folder() {
        let dir = tempfile::tempdir().unwrap();
        assert!(file_in(dir.path(), "../config.toml").is_err());
        assert!(file_in(dir.path(), "/etc/passwd").is_err());
        assert!(file_in(dir.path(), "templates/a.dcm").is_ok());
        assert!(load(None, "a.dcm").err().unwrap().to_string().contains("files folder"));
    }
}
