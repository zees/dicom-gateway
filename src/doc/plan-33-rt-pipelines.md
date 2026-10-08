# Plan 33 — RT pipelines: generated instances on dedicated AE titles

> *Status: plan written 2026-10-08 after a design discussion the same day; all open questions answered the same day. Not built.*

## Motivation

Two RT test scenarios need instances that the sender does not have:

1. **Training sessions (template plan and dose).** Several user groups get the
   same CT data set, each copy with its own artificial patient name, ID and
   UIDs. Each group contours an RT Structure Set and sends CT and RTSTRUCT
   to the gateway. A prepared RT Plan and RT Dose (made once against the
   original CT) should then arrive at the target as if they belonged to that
   group: same patient, same study, same Frame of Reference, the plan
   referencing the group's structure set, and the dose referencing the plan.
2. **Dose without plan (dummy plan).** Test data sometimes has an RT Dose and
   an RT Structure Set but no RT Plan. Many consumers need the plan to link
   dose and structure set. The gateway should create a plan **without beams**
   that only does that.

Both are for **test environments only**. Neither should happen to normal
traffic: an RTSTRUCT sent to the gateway's usual AE title must pass through
exactly as today.

## Decisions (2026-10-08)

| Topic | Decision |
|---|---|
| Model | **Pipe-through.** Instances are forwarded to the backend as today; the pipeline creates additional instances and sends them to the same backend |
| Trigger | **Called AE title.** Each pipeline has its own AE title; every other called AE title behaves as today |
| Template selection (UC1) | **One template (one RTPLAN + one RTDOSE) per AE title** |
| Target study (UC1) | **The group's study**: the generated plan and dose get the RTSTRUCT's Study Instance UID, new Series and SOP Instance UIDs |
| Emit timing (UC1) | **At the end of the association** (release or abort), not at once: nothing is time-critical, and the target then has the CT before a plan references it |
| Correlation (UC2) | **Across associations**, by Patient ID + Frame of Reference UID, within a time window (default 60 s) |
| Destination | **The backend only.** Generated instances are not sent back to the calling AE |
| Frontend | **DIMSE SCP only** for now; STOW-RS later |
| Backend | **Any backend.** DIMSE first, but DICOMweb and the archive work the same, since generated instances are ordinary `store` calls |
| Configuration | **Declarative TOML**, one entry per pipeline; no scripting language and no config editor support |

## Why no scripting language

Both use cases are fixed, domain-specific actions with a few parameters. The
hard part is not flexibility but RT correctness: which references to rewrite,
ROI numbers, UID consistency, Frame of Reference. A script API would push that
onto every script author. Built-in actions can be validated at startup
(`Config::validate`), unit tested, and edited in the config editor like any
other key.

The internal shape (*observe → correlate → generate → emit*) leaves room for a
scripted action later (e.g. Rhai) as one more `action` value, without changing
routing or the hook.

Pipelines are configured in the TOML file only. The admin UI's config editor
does not get a form for them; it keeps unknown blocks as they are (`toml_edit`
round-trip), so saving from the editor does not lose them.

## Configuration

```toml
# Instances sent to this AE title get a template plan and dose per RTSTRUCT.
[[frontend.scp.pipelines]]
ae_title  = "RT-TRAINING"
action    = "template_plan_dose"
template  = "./templates/course-2026"   # folder with exactly one RTPLAN and one RTDOSE
roi_match = "name"                      # "name" (remap by ROI Name, drop if absent) or "drop"

# Doses sent to this AE title without their plan get a beamless plan.
[[frontend.scp.pipelines]]
ae_title    = "RT-LINKPLAN"
action      = "dummy_rt_plan"
settle_secs = 60
plan_label  = "LINK-ONLY"
```

`validate` refuses:

- a pipeline `ae_title` equal to `[frontend.scp] ae_title`, or used twice
  (compared trimmed, case-sensitive, as DICOM does);
- an AE title longer than 16 characters or with characters invalid for AE;
- an unknown `action`;
- `template_plan_dose` without `template`, or a template folder that does not
  hold exactly one RT Plan and one RT Dose, or whose dose does not reference
  the plan (see "Template checks");
- `settle_secs` of 0 or above 3600;
- pipelines while `[frontend] mode` has no DIMSE SCP.

Pipelines are global for the instance, not per backend. The config watcher's
restart on change applies as for every other key.

## Architecture

### Routing by called AE title

The SCP accepts any called AE title today: `GatewayAccessControl::check_access`
ignores `_called_ae_title` ([auth.rs](../dimse/auth.rs)), and the handler reads
it only for the Associations view (`AssocDetails::called_aet` in
[handler.rs](../dimse/scp/handler.rs)). So routing needs no change to
negotiation: once the association is established, `run_association` looks up
`assoc.called_ae_title()` in the pipeline registry. A match gives an
`Option<Arc<Pipeline>>` for the whole association; no match means `None` and
the association runs exactly as today.

The pipeline AE titles are also listed in the Associations view (called AE is
already shown) and in the startup log, so it is visible which associations ran
through which pipeline.

### The hook: after a successful C-STORE

The frontends take `&Backend` (an enum; `BackendTrait` uses `async fn` and is
not object-safe), and C-GET, C-MOVE, SEND-RS and the archive browser all use
the same backend. A `Backend::Pipeline` arm wrapping another backend would
touch every `match` on `Backend` and would apply to retrieves that have
nothing to do with the pipeline.

Instead the pipeline is a **hook beside the backend**, called from the C-STORE
path in `run_association` after the store succeeded and **after the
C-STORE-RSP was sent**, so the sender is never slowed down:

```rust
pub trait PipelineAction: Send + Sync {
    /// Sees every instance stored on this pipeline's AE title.
    fn observe(&self, instance: &InstanceData, ctx: &ObserveCtx);
    /// The association ended (A-RELEASE or abort).
    fn association_closed(&self, ctx: &ObserveCtx) {}
}
```

`observe` only parses the attributes it needs (sparse read, as
`extract_transfer_uids` does) and hands any work to a background task. The
pipeline holds its own `Arc<Backend>` (the process-wide one), so it can emit
instances outside of any association. That is needed for UC2's timer.

`ObserveCtx` carries an association id, the calling AE title, the peer
address and the token of the store (for backends that relay the client
token). `association_closed` is called from `run_association`'s exit path for
release and abort alike, so per-association state is always released.

`AlreadyStored` (archive duplicate) counts as observed like `New`: the
instance is at the target either way.

### Emitting generated instances

Generated instances go to `backend.store_batch(&[plan, dose], token)` in
reference order (plan before dose), so the DIMSE backend sends them over one
association. The DIMSE backend proposes the SOP class and transfer syntax of
each instance it stores ([backend/dimse.rs](../backend/dimse.rs) `store`,
`store_batch`), so RT Plan and RT Dose need no extra configuration even if the
sender never sent one.

**Transfer syntax:** generated instances are encoded in the transfer syntax of
the trigger instance (the RTSTRUCT for UC1, the RTDOSE for UC2). That syntax
just reached the gateway, and the target is likely to accept it too. Template
pixel data (the dose grid) is copied as is; a template in an encapsulated
syntax is refused by `validate`.

**Failures** never change the status of the original C-STORE, which has
already been answered. They are logged at `warn` with the pipeline name and
the trigger's SOP Instance UID, and the generated instance appears in the
Transfers view as failed. No retry: for a test setup, sending the RTSTRUCT
again is the retry (and is idempotent, see UIDs).

Generated instances appear in the Transfers view as outgoing entries marked
`generated by <pipeline ae_title>`, and the Performance tab records the
backend store as usual.

### UIDs

All generated UIDs are **deterministic**: `2.25.<decimal of the first 128 bits
of SHA-256(pipeline ae_title | trigger SOP Instance UID | role)>`, where role is
`plan-series`, `plan`, `dose-series` or `dose`. Sending the same RTSTRUCT again
produces the same plan and dose UIDs, so the target replaces (or, for the
archive, keeps) the earlier copy instead of collecting duplicates.

### Module layout

| Module | Role |
|---|---|
| `src/pipeline/mod.rs` | `PipelineRegistry` built from config (AE title → pipeline), `PipelineAction`, `ObserveCtx`, emit helper |
| `src/pipeline/rt.rs` | Shared RT helpers: sparse read of RT references, patient/study attribute copy, deterministic UIDs, encoding a dataset in a given transfer syntax |
| `src/pipeline/template_plan_dose.rs` | UC1 |
| `src/pipeline/dummy_rt_plan.rs` | UC2, including the correlation table and its timer |

## UC1 — `template_plan_dose`

### Template checks (at startup)

The template folder holds one RTPLAN and one RTDOSE, decoded once and kept in
memory (`InMemDicomObject`; a dose grid is a few MB). Checked:

- the dose's `ReferencedRTPlanSequence` points at the template plan;
- both share one Frame of Reference UID;
- the plan's `ReferencedStructureSetSequence` exists (its target is replaced);
- the dose's transfer syntax is native (not encapsulated).

The ROI references in the plan (`DoseReferenceSequence` /
`ReferencedROINumber`, and `ReferencedROINumber` in any
`FractionGroupSequence` / `ReferencedDoseReferenceSequence`) are recorded with
the ROI **names** from the template's structure set, if the template folder
holds one (optional third file). Without it, `roi_match = "name"` behaves like
`"drop"` and `validate` warns.

### On an RTSTRUCT

Trigger: an instance with SOP Class RT Structure Set Storage
(`1.2.840.10008.5.1.4.1.1.481.3`). Other instances on the pipeline AE title
(the CT) pass through and are not looked at further.

The RTSTRUCT alone carries everything needed, so UC1 needs no correlation
across associations. It does **wait for the end of the association**: so
that the target has the CT before it gets a plan that refers to it (some
TPS check this), nothing is generated while instances are still arriving.

- `observe` records each successfully stored RTSTRUCT of the association
  (its parsed attributes, transfer syntax and token), keyed by the association
  id. Pixel data and the CT are not kept.
- `association_closed` takes that list and generates and emits a plan and
  dose per RTSTRUCT, in a background task. An aborted association counts the
  same as a released one: the RTSTRUCTs that were stored are at the target.
- The same RTSTRUCT stored twice in one association is generated once.

The generated attributes:

| Generated attribute | Source |
|---|---|
| Patient's Name, Patient ID, Issuer of Patient ID, Birth Date, Sex | RTSTRUCT |
| Study Instance UID, Study Date/Time, Study ID, Accession Number, Referring Physician | RTSTRUCT |
| Frame of Reference UID (both) | RTSTRUCT `ReferencedFrameOfReferenceSequence[0]` |
| Series Instance UID, SOP Instance UID (both) | deterministic, see UIDs |
| Series Number | template value; Instance Number 1 |
| Plan `ReferencedStructureSetSequence` | the RTSTRUCT's SOP Class / Instance UID |
| Dose `ReferencedRTPlanSequence` | the generated plan |
| Dose `ReferencedStructureSetSequence` (if the template has one) | the RTSTRUCT |
| Plan `ReferencedDoseSequence` (if the template has one) | the generated dose |
| ROI number references | remapped by ROI Name to the RTSTRUCT's `StructureSetROISequence`; references without a match are removed (and logged) |
| Instance Creation Date/Time, Content Date/Time | now |
| Everything else (beams, fraction scheme, dose grid, `ImagePositionPatient`) | template, unchanged |

The dose grid stays geometrically valid because all groups' CTs share the
original CT's geometry; only the FoR UID differs. The pipeline does not see
the CT (it only looks at RTSTRUCTs), so it cannot check this. Matching
geometry remains the operator's responsibility and is stated in the manual.

**Precondition stated in the manual:** each group's CT copy must have its own
Study, Series, SOP Instance and Frame of Reference UIDs, not only a different
name. With shared UIDs every target (the archive included) mixes or
overwrites the groups' data.

## UC2 — `dummy_rt_plan`

### Correlation table

One table per pipeline, shared by all its associations, in memory only:

- **Key:** (Patient ID, Frame of Reference UID).
- **Entry:** the doses seen (SOP Instance UID, referenced plan UID if any,
  study, transfer syntax), the structure sets seen (SOP Instance UID, study,
  patient attributes, Structure Set Date/Time), the plan SOP Instance UIDs
  seen, the token of the last store, and a deadline.
- **Observed classes:** RT Dose, RT Structure Set, RT Plan (and Ion Plan) Storage.
  Everything else passes through without an entry.

Each observed instance (re)sets its key's deadline to now + `settle_secs`.
When a deadline passes (one tokio task per pipeline, sleeping until the
earliest deadline), the entry is evaluated once and removed:

1. For each dose whose referenced plan UID was **not** seen as a plan:
   - if the entry has a structure set: create the dummy plan (below) and emit it;
   - if not: log `dose <uid> without structure set for FoR <uid>; no plan created`.
2. If several structure sets share the key, take the one with the latest
   Structure Set Date/Time (falling back to arrival order) and log the choice.
3. Several doses referencing the same missing plan UID get one plan.

So it does not matter whether dose and structure set come in one association
or several, nor in which order, as long as they arrive within the window. A
real plan arriving within the window suppresses the dummy plan.

### The dummy plan

The RT Plan IOD does not require beams: the RT Beams module is conditional on
a fraction scheme with beams (PS3.3 A.20). The plan has:

| Module / attribute | Value |
|---|---|
| Patient, General Study | copied from the structure set |
| RT Series | Modality `RTPLAN`, new deterministic Series Instance UID, Series Description `<plan_label>` |
| Frame of Reference | the key's FoR UID |
| General Equipment | Manufacturer `DICOM Gateway`, Station Name = instance name |
| SOP Instance UID | **the UID the dose already references** in `ReferencedRTPlanSequence` |
| RT General Plan | RT Plan Label `<plan_label>`, RT Plan Name "Generated to link dose and structure set", RT Plan Date/Time = now, RT Plan Geometry `PATIENT`, `ReferencedStructureSetSequence` → the chosen structure set |
| Plan Intent | `VERIFICATION` |
| Approval | Approval Status `UNAPPROVED` |
| RT Fraction Scheme, RT Beams | absent |

Reusing the referenced UID means the dose, already forwarded unchanged, now
resolves at the target without being modified.

**Not supported in this plan:** a dose without `ReferencedRTPlanSequence`. It
would have to be held back for the whole window, modified and then sent,
which breaks the pipe-through. It is logged at `warn` and passed through as is.

### Accepted limitations (test use only)

- The plan reaches the target up to `settle_secs` after the last related
  instance.
- The table is lost on restart; entries pending at that moment produce no plan.
- If the real plan arrives after the window, it has the dummy's SOP Instance
  UID; the target sees a duplicate (the archive keeps the dummy, see plan 32).
- The table is bounded (e.g. 10,000 keys; the oldest are evaluated early if
  exceeded) so a misconfigured sender cannot grow it without limit.

## Phases

1. **Config + routing**: `[[frontend.scp.pipelines]]` in `config.rs` with
   `validate`; `PipelineRegistry`; lookup of the called AE title in
   `run_association`; the hook call after the C-STORE-RSP; startup log line.
   With no action implemented yet, a test pipeline that only counts observed
   instances proves the routing.
2. **RT helpers** (`rt.rs`): sparse read of the needed attributes,
   deterministic UIDs, dataset encoding in a given transfer syntax, emit via
   `store_batch` with Transfers entries.
3. **UC1** `template_plan_dose`: template loading and checks, the
   per-association RTSTRUCT list, generation at association end, ROI
   remapping.
4. **UC2** `dummy_rt_plan`: correlation table, deadline task, plan
   generation.
5. **Docs**: configuration reference (TOML only; a test that a save from the
   config editor keeps `[[frontend.scp.pipelines]]`); a manual use case page ("RT training
   and test pipelines", including the CT UID precondition and the UC2
   limitations); DCS: the SCP answers on the pipeline AE titles and the
   gateway acts as creator of RT Plan / RT Dose instances; an arc42 ADR
   ("pipelines are a hook beside the backend, routed by called AE title, no
   scripting"); STRIDE: a pipeline AE title lets any caller allowed on the SCP
   make the gateway create instances at the target. That is no more than the
   caller could send itself, but it is noted.

## Verification

1. A C-STORE of an RTSTRUCT to the gateway's usual AE title: forwarded, nothing
   generated (unit test on the hook and live).
2. UC1, DIMSE backend to a scratch archive instance: send CT + RTSTRUCT of two
   groups to `RT-TRAINING`. Nothing is generated before each association
   ends. Then each group's study holds CT, RTSTRUCT, one RTPLAN and one
   RTDOSE; patient, study and FoR match the group; the plan references the
   group's RTSTRUCT and the dose the plan; ROI references point at existing
   ROI numbers of that RTSTRUCT. An association aborted after the RTSTRUCT
   was stored still produces its plan and dose.
3. UC1: send the same RTSTRUCT again. The plan and dose have the same UIDs as
   before.
4. UC1 with a DICOMweb backend: the plan and dose arrive by STOW-RS.
5. UC2: dose and RTSTRUCT in one association → one dummy plan after
   `settle_secs`, with the UID the dose references, `ReferencedStructureSetSequence`
   to the RTSTRUCT, and no beams. A DICOM validator (dciodvfy) reports no
   errors for the plan.
6. UC2: dose and RTSTRUCT in two associations 20 s apart, in both orders →
   one plan. 90 s apart (window 60 s) → no plan, and the log says why.
7. UC2: dose, RTSTRUCT and the real plan within the window → no dummy plan.
8. UC2: dose without `ReferencedRTPlanSequence` → forwarded unchanged, warning
   logged.
9. A failing backend for the generated instances: the original C-STOREs still
   answer success; the failures show in the log and the Transfers view.
10. `validate` refuses each invalid configuration listed under
    "Configuration".

## Decided later (2026-10-08)

1. **UC1 trigger timing:** wait for the end of the association, release or
   abort. Nothing here is time-critical.
2. **Generated instances back to the sender:** no. They are only forwarded to
   the backend.
3. **Config editor:** not needed. The pipelines are configured in the TOML
   file only.
