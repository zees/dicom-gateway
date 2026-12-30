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
//! Scripted pipelines (plan 33): instances sent to a pipeline's called AE
//! title run through a Rhai script on their way to the backend.
//!
//! A pipeline is a hook beside the backend, not a backend of its own. The
//! SCP picks it per association by called AE title and calls it
//!
//! - before a C-STORE reaches the backend (`on_receive`, which may change
//!   the instance),
//! - after the C-STORE-RSP is out (`on_stored`),
//! - when the association ends (`on_association_closed`),
//!
//! and the pipeline itself calls `on_settled` once a `collect` key has been
//! quiet. Whatever a hook `emit`s is stored to the same backend. Associations
//! to any other AE title never see a pipeline.

mod dataset;
pub mod params;
mod script;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use rhai::{Array, ImmutableString};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::audit::{context::Parties, Actor, AuditScope, DataAction, ScopeTemplate};
use crate::backend::{Backend, BackendTrait, InstanceData, ReadAheadBudget, Stored};
use crate::config::{PipelineConfig, ScpConfig};
use crate::telemetry::Task;
use crate::tui::GatewayState;
use crate::tui::state::{SubscriptionEvent, TransferEntry, TransferProtocol};

use dataset::Dataset;
use script::{Ctx, Script, Shared};

/// The pipelines of the SCP, by called AE title.
#[derive(Default)]
pub struct PipelineRegistry {
    by_aet: HashMap<String, Arc<Pipeline>>,
}

impl PipelineRegistry {
    /// Compile every `[[frontend.scp.pipelines]]` script. Fails on one that
    /// does not compile, so the SCP does not start half configured.
    pub fn build(scp: &ScpConfig, backend: Arc<Backend>, gateway: Arc<GatewayState>) -> Result<Self> {
        let mut by_aet = HashMap::new();
        for cfg in &scp.pipelines {
            let emitter = Emitter::to_backend(cfg.ae_title.trim(), Arc::clone(&backend), Arc::clone(&gateway));
            let pipeline = Pipeline::new(cfg, emitter).inspect_err(|e| {
                warn!(ae_title = %cfg.ae_title.trim(), error = %format!("{e:#}"), "Pipeline refused; the SCP does not start");
            })?;
            if pipeline.script.hooks.on_settled {
                if backend.relays_without_fallback_token() {
                    warn!(ae_title = %pipeline.ae_title,
                          "Pipeline on_settled stores with no client token and the backend has no auth_token \
                           (yet: the admin API may set one); a backend that requires a token will refuse those instances");
                }
                tokio::spawn(Arc::clone(&pipeline).run_settled());
            }
            info!(ae_title = %pipeline.ae_title, script = %cfg.script.display(), "Pipeline ready");
            by_aet.insert(pipeline.ae_title.clone(), pipeline);
        }
        Ok(Self { by_aet })
    }

    /// The pipeline an association to `called_aet` runs through, if any.
    pub fn for_called_aet(&self, called_aet: &str) -> Option<Arc<Pipeline>> {
        self.by_aet.get(called_aet.trim()).cloned()
    }

    /// Close hooks still running and emitted batches not yet stored, across
    /// every pipeline.
    pub fn pending(&self) -> usize {
        self.by_aet.values().map(|p| p.pending.count()).sum()
    }

    /// Wait until no pipeline has a close hook running or an emitted batch
    /// not yet stored. Shutdown calls it after the last association ends, so
    /// a restart does not cut work whose sender has already been told the
    /// association succeeded. `on_settled` keys still waiting for their quiet
    /// period are not work yet and are not waited for.
    pub async fn wait_idle(&self) {
        for p in self.by_aet.values() {
            p.pending.wait_idle().await;
        }
    }
}

/// A count of a pipeline's work that outlives the association that started
/// it, with a way to wait for it to reach zero.
#[derive(Default)]
struct Pending {
    count: AtomicUsize,
    idle: tokio::sync::Notify,
}

/// One unit of [`Pending`] work; dropping it ends the unit.
struct PendingGuard(Arc<Pending>);

impl Pending {
    fn begin(self: &Arc<Self>) -> PendingGuard {
        self.count.fetch_add(1, Ordering::SeqCst);
        PendingGuard(Arc::clone(self))
    }

    fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    async fn wait_idle(&self) {
        loop {
            // Registered before the count is read, so a guard dropped in
            // between still wakes this waiter.
            let woken = self.idle.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            if self.count() == 0 {
                return;
            }
            woken.await;
        }
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if self.0.count.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

/// Compile every pipeline of `scp`, without running anything: what the
/// config editor checks before it saves. Parameter problems do not fail it;
/// the editor shows them on the pipeline's card.
pub fn check_all(scp: &ScpConfig) -> Result<()> {
    for cfg in &scp.pipelines {
        Pipeline::new(cfg, Emitter::Collect(Arc::default()))?;
    }
    Ok(())
}

/// What the config editor shows for one pipeline row.
pub struct Inspection {
    /// The script's declaration: `Ok(None)` when it declares nothing,
    /// `Err` when it does not compile.
    pub declared: Result<Option<Vec<params::ParamSpec>>, String>,
    /// What is wrong with the configured parameters, if anything.
    pub params_problem: Option<String>,
}

/// Compile `script` and check `given` against its declaration.
pub fn inspect(script: &Path, files: Option<&Path>, given: &toml::Table) -> Inspection {
    match Script::compile("EDITOR", script, files.map(Path::to_path_buf)) {
        Err(e) => Inspection { declared: Err(format!("{e:#}")), params_problem: None },
        Ok(s) => Inspection {
            params_problem: Some(s.parameters(given, files).problems.join("; ")).filter(|p| !p.is_empty()),
            declared: Ok(s.declared),
        },
    }
}

/// What the SCP knows about the C-STORE a hook sees.
pub struct ObserveCtx<'a> {
    pub assoc_id: u64,
    pub calling_aet: &'a str,
    pub token: Option<&'a str>,
}

pub struct Pipeline {
    pub ae_title: String,
    script: Script,
    shared: Arc<Shared>,
    emitter: Emitter,
    /// Close hooks running and emitted batches not yet stored.
    pending: Arc<Pending>,
}

impl Pipeline {
    fn new(cfg: &PipelineConfig, emitter: Emitter) -> Result<Arc<Self>> {
        let ae_title = cfg.ae_title.trim().to_string();
        let script = Script::compile(&ae_title, &cfg.script, cfg.files.clone())
            .with_context(|| format!("pipeline {ae_title}"))?;
        // A parameter problem warns and does not stop the pipeline: an
        // instance that does not start cannot be repaired from the browser
        // editor, and the files a parameter names may only arrive later.
        let checked = script.parameters(&cfg.params, cfg.files.as_deref());
        if !checked.problems.is_empty() {
            warn!(ae_title = %ae_title, problems = %checked.problems.join("; "),
                  "Pipeline parameters do not match the script's parameters(); starting anyway");
        }
        let shared = Arc::new(Shared::new(&ae_title, &checked.params, script.hooks.on_settled));
        Ok(Arc::new(Self { ae_title, script, shared, emitter, pending: Arc::default() }))
    }

    pub fn has_on_receive(&self) -> bool {
        self.script.hooks.on_receive
    }

    pub fn has_on_stored(&self) -> bool {
        self.script.hooks.on_stored
    }

    /// `on_receive`: the instance to forward instead, or `None` to forward
    /// it unchanged. An error fails the C-STORE. Blocks for the script.
    pub fn receive(&self, instance: &InstanceData, ctx: &ObserveCtx) -> Result<Option<InstanceData>> {
        if !self.script.hooks.on_receive {
            return Ok(None);
        }
        let c = Ctx::new(&self.shared, Some(ctx.assoc_id), ctx.calling_aet, false);
        let result = self.script.call("on_receive", (c, Dataset::from_instance(instance)))?;
        if result.is_unit() {
            return Ok(None);
        }
        let mut ds: Dataset = result
            .try_cast()
            .ok_or_else(|| anyhow!("on_receive must return the dataset or nothing"))?;
        if ds.untouched().is_some() {
            return Ok(None);
        }
        let out = dataset::encode(&mut ds)?;
        if out.sop_class_uid != instance.sop_class_uid || out.sop_instance_uid != instance.sop_instance_uid {
            bail!("on_receive may not change the SOP Class or SOP Instance UID; emit a new instance instead");
        }
        Ok(Some(out))
    }

    /// `on_stored`, after the C-STORE-RSP is out. Blocks for the script, so
    /// the hooks of one association run in order; what it emits is sent in
    /// the background, once the emit queue has room for it.
    pub fn stored(&self, instance: &InstanceData, ctx: &ObserveCtx) {
        if !self.script.hooks.on_stored {
            return;
        }
        let c = Ctx::new(&self.shared, Some(ctx.assoc_id), ctx.calling_aet, true);
        let trigger = instance.sop_instance_uid.clone();
        match self.script.call("on_stored", (c.clone(), Dataset::from_instance(instance))) {
            Ok(_) => self.dispatch(&trigger, c, ctx.token),
            Err(e) => warn!(pipeline = %self.ae_title, sop = %trigger, error = %e, "Pipeline hook failed"),
        }
    }

    /// The association ended, released or aborted.
    pub fn association_closed(self: &Arc<Self>, assoc_id: u64, calling_aet: &str, token: Option<&str>) {
        if !self.script.hooks.on_association_closed {
            self.shared.drop_association(assoc_id);
            return;
        }
        let this = Arc::clone(self);
        let (calling_aet, token) = (calling_aet.to_string(), token.map(str::to_string));
        // Counted from here, before the association's handler returns, so a
        // shutdown that sees the association gone also sees this hook.
        let held = self.pending.begin();
        tokio::task::spawn_blocking(move || {
            this.closed_now(assoc_id, &calling_aet, token.as_deref());
            drop(held);
        });
    }

    fn closed_now(&self, assoc_id: u64, calling_aet: &str, token: Option<&str>) {
        let c = Ctx::new(&self.shared, Some(assoc_id), calling_aet, true);
        match self.script.call("on_association_closed", (c.clone(),)) {
            Ok(_) => self.dispatch("association end", c, token),
            Err(e) => warn!(pipeline = %self.ae_title, error = %e, "Pipeline hook failed"),
        }
        self.shared.drop_association(assoc_id);
    }

    /// Call `on_settled` for every `collect` key once it is quiet.
    async fn run_settled(self: Arc<Self>) {
        loop {
            let (key, items) = self.shared.next_settled().await;
            let this = Arc::clone(&self);
            let _ = tokio::task::spawn_blocking(move || this.settle(key, items)).await;
        }
    }

    fn settle(&self, key: String, items: Array) {
        let c = Ctx::new(&self.shared, None, "", true);
        match self.script.call("on_settled", (c.clone(), ImmutableString::from(key.as_str()), items)) {
            Ok(_) => self.dispatch(&key, c, None),
            Err(e) => warn!(pipeline = %self.ae_title, key = %key, error = %e, "Pipeline hook failed"),
        }
    }

    /// Encode what a hook emitted and hand it to the emitter.
    fn dispatch(&self, trigger: &str, c: Ctx, token: Option<&str>) {
        let assoc_id = c.assoc_id;
        let mut batch = Vec::new();
        for mut ds in c.take_emitted() {
            match dataset::encode(&mut ds) {
                Ok(instance) => batch.push(instance),
                Err(e) => warn!(pipeline = %self.ae_title, trigger, error = %e, "Emitted dataset dropped"),
            }
        }
        if !batch.is_empty() {
            self.emitter.submit(trigger, assoc_id, batch, token, self.pending.begin());
        }
    }
}

/// Calls [`Pipeline::association_closed`] however the association handler
/// is left.
pub struct ClosedGuard {
    pub pipeline: Option<Arc<Pipeline>>,
    pub assoc_id: u64,
    pub calling_aet: String,
    pub token: Option<String>,
}

impl Drop for ClosedGuard {
    fn drop(&mut self) {
        if let Some(p) = &self.pipeline {
            p.association_closed(self.assoc_id, &self.calling_aet, self.token.as_deref());
        }
    }
}

// ── Emitting ──────────────────────────────────────────────────────────────────

/// Bytes of emitted instances one pipeline holds before its hooks wait for
/// the backend to catch up.
const EMIT_QUEUE_BYTES: usize = 64 << 20;

struct Batch {
    trigger: String,
    /// The association whose hook emitted it; none for `on_settled`.
    assoc_id: Option<u64>,
    instances: Vec<InstanceData>,
    token: Option<String>,
    /// The batch's share of the queue budget, given back once it is stored.
    _held: Option<tokio::sync::OwnedSemaphorePermit>,
    /// Counts the batch as pipeline work until it is stored (or dropped).
    _pending: PendingGuard,
}

/// Where emitted instances go: the backend, in the order they were emitted,
/// or a list (the offline test and unit tests).
enum Emitter {
    Backend { tx: mpsc::UnboundedSender<Batch>, budget: ReadAheadBudget },
    Collect(Arc<Mutex<Vec<InstanceData>>>),
}

impl Emitter {
    /// Create inside the Tokio runtime.
    fn to_backend(ae_title: &str, backend: Arc<Backend>, gateway: Arc<GatewayState>) -> Self {
        Self::to_backend_with_limit(ae_title, backend, gateway, EMIT_QUEUE_BYTES)
    }

    fn to_backend_with_limit(ae_title: &str, backend: Arc<Backend>, gateway: Arc<GatewayState>, limit: usize) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<Batch>();
        let ae_title = ae_title.to_string();
        tokio::spawn(async move {
            while let Some(batch) = rx.recv().await {
                store(&ae_title, &backend, &gateway, batch).await;
            }
        });
        Emitter::Backend { tx, budget: ReadAheadBudget::with_limit(limit) }
    }

    /// Queue `instances` for the backend. When the batches not yet stored
    /// hold the whole budget, this waits for them, so a backend slower than
    /// the script holds up the hook instead of filling memory. A batch larger
    /// than the budget waits until nothing else is queued. Blocks; call it
    /// from the hooks' blocking threads only.
    fn submit(&self, trigger: &str, assoc_id: Option<u64>, instances: Vec<InstanceData>, token: Option<&str>, pending: PendingGuard) {
        match self {
            Emitter::Backend { tx, budget } => {
                let len: u64 = instances.iter().map(|i| i.payload.len()).sum();
                let held = budget.reserve_blocking(usize::try_from(len).unwrap_or(usize::MAX));
                let _ = tx.send(Batch {
                    trigger: trigger.to_string(),
                    assoc_id,
                    instances,
                    token: token.map(str::to_string),
                    _held: held,
                    _pending: pending,
                });
            }
            Emitter::Collect(list) => list.lock().unwrap_or_else(|e| e.into_inner()).extend(instances),
        }
    }
}

/// Store one batch. A failure is logged and never touches the status of the
/// C-STOREs that led to it.
///
/// Audited (plan 43) as instances the pipeline created (DICOM Instances
/// Accessed, create) and, for a relaying backend, their transfer to it with
/// the pipeline as requestor.
async fn store(ae_title: &str, backend: &Backend, gateway: &GatewayState, batch: Batch) {
    let started = Instant::now();
    let outcomes = backend.store_batch(&batch.instances, batch.token.as_deref()).await;
    if let Some(t) = gateway.perf.telemetry() {
        let mut about = vec![("dicom_gateway.instances", batch.instances.len() as i64)];
        about.extend(batch.assoc_id.map(|id| ("dicom_gateway.association.id", id as i64)));
        t.background(Task::PipelineStore, started.elapsed(), outcomes.iter().all(Result::is_ok), &about);
    }
    let mut audit = gateway.audit().map(|ctx| {
        let actor = Actor::pipeline(ae_title);
        let token = batch.token.as_deref();
        let created = AuditScope::new(&ctx.sink, ScopeTemplate::Accessed { actor: actor.clone(), action: DataAction::Create });
        (Parties::new(ctx, actor, backend.audit_node(), backend.audit_credential(token)).inbound(), created)
    });
    for (instance, outcome) in batch.instances.into_iter().zip(outcomes) {
        if let Some((transfer, created)) = audit.as_mut() {
            let ids = crate::dimse::scp::pdu::instance_ids(&instance);
            transfer.add(&ids, &instance.sop_class_uid, None, Some(outcome.is_ok()));
            if !ids.study_uid.is_empty() {
                let (patient, accession) = (ids.patient.as_ref(), ids.accession.as_deref());
                created.add(&ids.study_uid, &instance.sop_class_uid, patient, accession, outcome.is_ok());
            }
        }
        let sop = instance.sop_instance_uid.clone();
        match outcome {
            Ok(stored) => {
                info!(pipeline = %ae_title, trigger = %batch.trigger, sop = %sop, sop_class = %instance.sop_class_uid,
                      "Pipeline instance stored via backend");
                let bytes = instance.payload.bytes().unwrap_or_default();
                let (study, series) = crate::dimse::scp::pdu::extract_transfer_uids(&bytes, &instance.transfer_syntax);
                if stored == Stored::New {
                    gateway.emit_subscription_event(SubscriptionEvent {
                        study_uid: study.clone(),
                        series_uid: series.clone(),
                        sop_uid: sop.clone(),
                        patient_update: false,
                    });
                }
                gateway.push_incoming(TransferEntry {
                    seq: 0,
                    sop_instance_uid: sop,
                    study_instance_uid: study,
                    series_instance_uid: series,
                    sop_class_uid: instance.sop_class_uid,
                    peer_aet: format!("{ae_title} (generated)"),
                    peer_addr: "pipeline".to_string(),
                    incoming: true,
                    protocol: TransferProtocol::Dimse,
                    time: std::time::SystemTime::now(),
                });
            }
            Err(e) => warn!(pipeline = %ae_title, trigger = %batch.trigger, sop = %sop, error = %e,
                            "Pipeline instance could not be stored"),
        }
    }
    if let Some((transfer, created)) = audit {
        transfer.complete();
        created.finish();
    }
}

// ── Offline test (`dicom-gateway pipeline-test`) ──────────────────────────────

/// What a run over files produced.
pub struct OfflineRun {
    /// Instances `on_receive` changed, as they would be forwarded.
    pub forwarded: Vec<InstanceData>,
    /// Everything the hooks emitted.
    pub generated: Vec<InstanceData>,
    /// Instances `on_receive` refused, with the reason.
    pub refused: Vec<(String, String)>,
}

/// Run `cfg`'s script over `inputs` as if they had arrived in one
/// association from `calling_aet`: `on_receive` and `on_stored` per
/// instance, then `on_association_closed`, then `on_settled` for every key
/// collected, without waiting for the quiet periods.
pub fn run_offline(cfg: &PipelineConfig, calling_aet: &str, inputs: &[PathBuf]) -> Result<OfflineRun> {
    let generated = Arc::new(Mutex::new(Vec::new()));
    let pipeline = Pipeline::new(cfg, Emitter::Collect(Arc::clone(&generated)))?;
    let mut run = OfflineRun { forwarded: Vec::new(), generated: Vec::new(), refused: Vec::new() };
    let ctx = ObserveCtx { assoc_id: 1, calling_aet, token: None };
    for path in inputs {
        let instance = read_instance(path)?;
        let instance = match pipeline.receive(&instance, &ctx) {
            Ok(Some(changed)) => {
                run.forwarded.push(changed.clone());
                changed
            }
            Ok(None) => instance,
            Err(e) => {
                run.refused.push((path.display().to_string(), e.to_string()));
                continue;
            }
        };
        pipeline.stored(&instance, &ctx);
    }
    if pipeline.script.hooks.on_association_closed {
        pipeline.closed_now(1, calling_aet, None);
    }
    for (key, items) in pipeline.shared.take_due(None) {
        pipeline.settle(key, items);
    }
    run.generated = std::mem::take(&mut *generated.lock().unwrap_or_else(|e| e.into_inner()));
    Ok(run)
}

/// `dicom-gateway pipeline-test`: run the pipeline `ae` of `config` over
/// `inputs` and write the results below `out`.
pub fn pipeline_test(
    config: &crate::config::Config,
    ae: &str,
    calling_aet: &str,
    inputs: &[PathBuf],
    out: &Path,
) -> Result<()> {
    let cfg = config
        .frontend
        .scp
        .pipelines
        .iter()
        .find(|p| p.ae_title.trim() == ae.trim())
        .ok_or_else(|| anyhow!("no [[frontend.scp.pipelines]] with ae_title = {ae:?}"))?;
    let mut files = Vec::new();
    for input in inputs {
        collect_files(input, &mut files)?;
    }
    let run = run_offline(cfg, calling_aet, &files)?;
    for (dir, instances) in [("forwarded", &run.forwarded), ("generated", &run.generated)] {
        if instances.is_empty() {
            continue;
        }
        let dir = out.join(dir);
        std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        for instance in instances.iter() {
            write_instance(instance, &dir.join(format!("{}.dcm", instance.sop_instance_uid)))?;
        }
    }
    println!("{} file(s) in, {} changed by on_receive, {} refused, {} generated",
             files.len(), run.forwarded.len(), run.refused.len(), run.generated.len());
    for (file, reason) in &run.refused {
        println!("refused {file}: {reason}");
    }
    for instance in &run.generated {
        println!("generated {} ({})", instance.sop_instance_uid, instance.sop_class_uid);
    }
    if !run.forwarded.is_empty() || !run.generated.is_empty() {
        println!("written to {}", out.display());
    }
    Ok(())
}

/// `path` itself, or every file below it, in name order.
fn collect_files(path: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if path.is_file() {
        out.push(path.to_path_buf());
        return Ok(());
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(path)
        .with_context(|| format!("cannot read {}", path.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    for entry in entries {
        collect_files(&entry, out)?;
    }
    Ok(())
}

/// A Part-10 file as the SCP would have received it.
pub fn read_instance(path: &Path) -> Result<InstanceData> {
    let file = dicom_object::open_file(path).with_context(|| format!("cannot read {}", path.display()))?;
    let ts = file.meta().transfer_syntax().trim_end_matches('\0').to_string();
    let obj = file.into_inner();
    let mut ds = Dataset::from_object(obj, Some(ts));
    // A fresh object encodes to the bytes a sender would have sent.
    dataset::encode(&mut ds)
}

/// Write an instance as a Part-10 file.
pub fn write_instance(instance: &InstanceData, path: &Path) -> Result<()> {
    use dicom_object::meta::FileMetaTableBuilder;
    let obj = dataset::decode_instance(instance)?;
    let meta = FileMetaTableBuilder::new()
        .media_storage_sop_class_uid(instance.sop_class_uid.as_str())
        .media_storage_sop_instance_uid(instance.sop_instance_uid.as_str())
        .transfer_syntax(instance.transfer_syntax.as_str());
    obj.with_meta(meta)
        .map_err(|e| anyhow!("{e}"))?
        .write_to_file(path)
        .map_err(|e| anyhow!("cannot write {}: {e}", path.display()))
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::tui::state::GatewayConfig;

    pub fn gateway() -> Arc<GatewayState> {
        GatewayState::new(GatewayConfig {
            config_name: "test".to_string(),
            dimse_scp: None,
            dicomweb_frontend: None,
            dicomweb_frontend_path: None,
            dimse_tls: false,
            dicomweb_tls: false,
            frontend_tls_cert: None,
            dimse_scu: None,
            dicomweb_backend: None,
            archive: None,
            auth_enabled: false,
            fhir_frontend_path: None,
            fhir_remote_endpoint: None,
            sop_classes_learned: false,
            sop_classes_negotiation: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom_core::{DataElement, PrimitiveValue, VR};
    use dicom_dictionary_std::tags;
    use dicom_object::InMemDicomObject;

    const CT: &str = "1.2.840.10008.5.1.4.1.1.2";

    /// A folder with `hooks.rhai` holding `source`, and two CT files.
    struct Setup {
        dir: tempfile::TempDir,
        inputs: Vec<PathBuf>,
    }

    fn ct(sop: &str, series_description: &str) -> InstanceData {
        let mut obj = InMemDicomObject::new_empty();
        for (tag, vr, value) in [
            (tags::SOP_CLASS_UID, VR::UI, CT),
            (tags::SOP_INSTANCE_UID, VR::UI, sop),
            (tags::PATIENT_ID, VR::LO, "P1"),
            (tags::STUDY_INSTANCE_UID, VR::UI, "1.2.3"),
            (tags::SERIES_INSTANCE_UID, VR::UI, "1.2.3.4"),
            (tags::SERIES_DESCRIPTION, VR::LO, series_description),
            (tags::ACCESSION_NUMBER, VR::SH, "A1"),
        ] {
            obj.put(DataElement::new(tag, vr, PrimitiveValue::from(value)));
        }
        let mut ds = Dataset::from_object(obj, Some(crate::dimse::EXPLICIT_VR_LE.to_string()));
        dataset::encode(&mut ds).unwrap()
    }

    fn setup(source: &str) -> Setup {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hooks.rhai"), source).unwrap();
        let mut inputs = Vec::new();
        for (sop, desc) in [("1.2.3.4.1", "CHEST"), ("1.2.3.4.2", "CHEST")] {
            let path = dir.path().join(format!("{sop}.dcm"));
            write_instance(&ct(sop, desc), &path).unwrap();
            inputs.push(path);
        }
        Setup { dir, inputs }
    }

    fn config(setup: &Setup, params: &str) -> PipelineConfig {
        PipelineConfig {
            ae_title: "TEST".to_string(),
            script: setup.dir.path().join("hooks.rhai"),
            files: Some(setup.dir.path().to_path_buf()),
            params: toml::from_str(params).unwrap(),
        }
    }

    fn value(instance: &InstanceData, tag: dicom_core::Tag) -> Option<String> {
        dataset::string_of(&dataset::decode_instance(instance).unwrap(), tag)
    }

    fn example(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("pipelines/examples").join(name)
    }

    #[test]
    fn the_series_description_example_appends_its_suffix_once() {
        let s = setup("");
        let mut cfg = config(&s, "suffix = \" [GW]\"");
        cfg.script = example("append_series_description.rhai");
        let run = run_offline(&cfg, "SENDER", &s.inputs).unwrap();
        assert_eq!(run.forwarded.len(), 2);
        assert_eq!(value(&run.forwarded[0], tags::SERIES_DESCRIPTION).as_deref(), Some("CHEST [GW]"));

        let again = tempfile::tempdir().unwrap();
        let path = again.path().join("a.dcm");
        write_instance(&run.forwarded[0], &path).unwrap();
        let run = run_offline(&cfg, "SENDER", &[path]).unwrap();
        assert!(run.forwarded.is_empty(), "already there: forwarded unchanged");
    }

    #[test]
    fn the_missing_attributes_example_fills_in_only_what_is_missing() {
        let s = setup("");
        let mut cfg = config(&s, "[defaults]\nInstitutionName = \"Example Hospital\"\nAccessionNumber = \"NONE\"");
        cfg.script = example("add_missing_attributes.rhai");
        let run = run_offline(&cfg, "SENDER", &s.inputs).unwrap();
        assert_eq!(run.forwarded.len(), 2);
        assert_eq!(value(&run.forwarded[0], tags::INSTITUTION_NAME).as_deref(), Some("Example Hospital"));
        assert_eq!(value(&run.forwarded[0], tags::ACCESSION_NUMBER).as_deref(), Some("A1"), "present: kept");
    }

    #[test]
    fn on_receive_may_neither_change_the_instance_uid_nor_emit() {
        let s = setup(r#"fn on_receive(ctx, ds) { ds.set("SOPInstanceUID", "9.9"); ds }"#);
        let run = run_offline(&config(&s, ""), "SENDER", &s.inputs).unwrap();
        assert_eq!(run.refused.len(), 2);
        assert!(run.refused[0].1.contains("may not change"), "{:?}", run.refused);

        let s = setup(r#"fn on_receive(ctx, ds) { ctx.emit(ds); }"#);
        let run = run_offline(&config(&s, ""), "SENDER", &s.inputs).unwrap();
        assert!(run.refused[0].1.contains("not available in on_receive"), "{:?}", run.refused);
    }

    #[test]
    fn what_an_association_collected_is_emitted_when_it_ends() {
        let s = setup(r#"
            fn on_stored(ctx, ds) {
                if ds.sop_class == "1.2.840.10008.5.1.4.1.1.2" { ctx.assoc_push("cts", ds.sop_instance_uid); }
            }
            fn on_association_closed(ctx) {
                let n = ctx.assoc_items("cts").len();
                let ds = new_dataset();
                ds.set("SOPClassUID", "1.2.840.10008.5.1.4.1.1.7");
                ds.set("SOPInstanceUID", derived_uid([ctx.ae_title, "summary"]));
                ds.set("SeriesDescription", `${n} from ${ctx.calling_aet}`);
                ctx.emit(ds);
            }
        "#);
        let run = run_offline(&config(&s, ""), "SENDER", &s.inputs).unwrap();
        assert!(run.forwarded.is_empty());
        assert_eq!(run.generated.len(), 1);
        assert_eq!(value(&run.generated[0], tags::SERIES_DESCRIPTION).as_deref(), Some("2 from SENDER"));
        assert!(run.generated[0].sop_instance_uid.starts_with("2.25."));
    }

    #[test]
    fn collected_items_settle_per_key_and_marks_are_remembered() {
        let s = setup(r#"
            fn on_stored(ctx, ds) {
                ctx.collect(ds.get("PatientID"), ds.sop_instance_uid, 60);
                ctx.mark("seen", ds.sop_instance_uid, 60);
            }
            fn on_settled(ctx, key, items) {
                let ds = load("template.dcm");
                ds.set("SOPInstanceUID", derived_uid([key]));
                ds.set("SeriesDescription", `${key}: ${items.len()}, marked ${ctx.is_marked("seen", items[0])}`);
                ctx.emit(ds);
            }
        "#);
        write_instance(&ct("5.5.5", "TEMPLATE"), &s.dir.path().join("template.dcm")).unwrap();
        let run = run_offline(&config(&s, ""), "SENDER", &s.inputs).unwrap();
        assert_eq!(run.generated.len(), 1);
        assert_eq!(value(&run.generated[0], tags::SERIES_DESCRIPTION).as_deref(), Some("P1: 2, marked true"));
    }

    /// Batches over the queue budget wait for earlier ones, and every one of
    /// them reaches the backend: the budget is given back after each store.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_emit_queue_is_bounded_and_drains() {
        let store_calls = Arc::new(Mutex::new(Vec::new()));
        let backend = Arc::new(Backend::Test {
            echo_ok: true,
            find_result: Default::default(),
            find_fail: false,
            retrieve_result: Default::default(),
            store_calls: Arc::clone(&store_calls),
            retrieve_stream: Default::default(),
            retrieve_options: Default::default(),
            inventory: None,
        });
        let one = ct("1.2.3.4.1", "CHEST");
        let limit = one.payload.len() as usize;
        let emitter = Emitter::to_backend_with_limit("TEST", backend, test_support::gateway(), limit);
        let pending = Arc::<Pending>::default();
        tokio::task::spawn_blocking(move || {
            for _ in 0..5 {
                emitter.submit("t", None, vec![one.clone(), one.clone()], None, pending.begin());
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(store_calls.lock().unwrap().len(), 10);
    }

    /// Shutdown waits for what outlives an association: the
    /// close hook, and then the batch it emitted until that batch is stored.
    /// The test holds the emit queue's receiver, so "not yet stored" lasts
    /// exactly as long as the test keeps the batch.
    #[tokio::test(flavor = "multi_thread")]
    async fn wait_idle_covers_the_close_hook_and_the_batch_it_emitted() {
        let s = setup(r#"
            fn on_association_closed(ctx) {
                let ds = new_dataset();
                ds.set("SOPClassUID", "1.2.840.10008.5.1.4.1.1.7");
                ds.set("SOPInstanceUID", "1.2.3.90");
                ds.set("StudyInstanceUID", "1.2.3");
                ctx.emit(ds);
            }
        "#);
        let (tx, mut rx) = mpsc::unbounded_channel::<Batch>();
        let emitter = Emitter::Backend { tx, budget: ReadAheadBudget::with_limit(EMIT_QUEUE_BYTES) };
        let pipeline = Pipeline::new(&config(&s, ""), emitter).unwrap();
        let registry = Arc::new(PipelineRegistry { by_aet: HashMap::from([("TEST".to_string(), Arc::clone(&pipeline))]) });

        pipeline.association_closed(1, "SENDER", None);
        assert!(registry.pending() >= 1, "the close hook is counted before association_closed returns");
        let waiting = Arc::clone(&registry);
        let waiter = tokio::spawn(async move { waiting.wait_idle().await });

        let batch = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("the close hook emitted")
            .expect("a batch");
        assert_eq!(batch.instances[0].sop_instance_uid, "1.2.3.90");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!waiter.is_finished(), "an emitted batch not yet stored is still pipeline work");
        assert_eq!(registry.pending(), 1);

        drop(batch);
        tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("idle once the batch is gone")
            .unwrap();
        assert_eq!(registry.pending(), 0);
    }

    #[tokio::test]
    async fn wait_idle_with_no_pipeline_work_returns_at_once() {
        let registry = PipelineRegistry::default();
        tokio::time::timeout(std::time::Duration::from_millis(100), registry.wait_idle())
            .await
            .expect("nothing to wait for");
    }

    #[test]
    fn a_failing_hook_is_logged_and_the_instance_still_counts() {
        let s = setup(r#"fn on_stored(ctx, ds) { throw "boom"; }"#);
        let run = run_offline(&config(&s, ""), "SENDER", &s.inputs).unwrap();
        assert!(run.refused.is_empty() && run.generated.is_empty());
        let s = setup(r#"fn on_stored(ctx, ds) { ctx.collect("k", 1, 5); }"#);
        assert!(run_offline(&config(&s, ""), "SENDER", &s.inputs).unwrap().generated.is_empty(),
                "collect without on_settled fails the hook, not the run");
    }
}
