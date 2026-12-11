# Plan 48 — Active collection: rule-driven query/retrieve into the archive

> *Status: written 2026-12-09, nothing built. Revised the same day after Christof clarified the workflow: queries cover a **time window** (the last hour, the last 24 hours), and a collection starts with a **baseline** that is walked month by month and then continues incrementally. A **candidate list** carries patients from the TMS stage to the PACS stage. Revised again: patient IDs are **assumed consistent** between TMS and PACS (both fed by the EHR, e.g. Epic), so the ID-mapping step is gone; a name/birth-date cross-check remains as a safeguard. All open decisions are settled (table at the end). **Scope:** a test prototype; what is learnt goes into a new product, so security and operational hardening are noted for that product, not built here.*

## Motivation

Today the gateway only reacts: data arrives because a peer sends it (C-STORE, STOW-RS) or because a client asks for it, and the backend is reached on behalf of that client.

The goal is a gateway that **collects on its own**. Rules query remote systems, such as a TMS (ARIA) for RT data and a PACS for follow-up imaging. They work out which patients and studies matter, and retrieve a selection into the **local archive backend**. A DICOM Browser connected to that archive then finds each patient's treatment periods and follow-up scans together, and builds its timeline from them. The gateway does not draw the timeline. It assembles the data the timeline is drawn from.

### The workflow this plan has to support

1. **Baseline on the TMS.** Query ARIA for all studies, **month by month** over the last two years. As each month's results arrive, extract the patients. For each patient:
   - query the RTRECORD series and their instances;
   - retrieve the **first and the last** treatment record, which give the treatment period;
   - put the patient on a **candidate list**, together with its treatment periods.
2. **Incremental on the TMS.** After that, query ARIA **once a day, at a set time,** for studies of the past 24 hours, or every hour for the last hour. Each run is small, and so is its reply. New patients and new treatment records update the candidate list.
3. **PACS stage.** Work through the candidates **one after the other**. Query the PACS for each patient's studies, again month by month. Look for a **pattern**, for example one or more studies roughly every three months after the end of treatment, which indicates follow-up scans. Retrieve what the rule considers relevant.

## Evaluation

### 1. "The SCU backend becomes a frontend": what changes

The data flow reverses. A remote node becomes a **source**, and data enters the archive without a client having sent it.

| Area | Today | With active collection | Consequence |
|---|---|---|---|
| **Topology** | One `[backend]` per instance; `dimse_client` / `dicomweb` *is* that backend | Several remote nodes at once (ARIA *and* PACS), next to the archive backend | A new list **`[[sources]]`**, independent of `[backend]`. Each source builds a `Backend::Dimse` / `Backend::DicomWeb` and uses it as a client only. The existing SCU and DICOMweb client code (pool, C-GET split, C-MOVE listener, learned SOP classes, retries, token, TLS) is reused unchanged. |
| **Who acts** | A peer (calling AE, mTLS identity, JWT) | The gateway itself, on behalf of a **collector** | No client token to relay: credentials are configured per source. The archive's `allowed_callers` do not apply. The actor in audit records, logs and the perf tab is `collector:<name>`. |
| **Ingest path** | Frontend → (pipeline) → `backend.store` | Source retrieve → `backend.store` | Retrieved instances take **the same store path** as frontend C-STOREs: changes feed, FHIR push, ATNA (plan 43), patient handling (plan 32), perf records. The browser cannot tell collected data from received data. |
| **Retrieve method** | C-GET / C-MOVE / WADO-RS for a client | The same, but nobody waits for the response | ARIA's DICOM service usually does **not** offer C-GET, so C-MOVE is needed. The **source must know the gateway's move listener as a move destination** (AE/host/port), configured on the remote system. |
| **Load on clinical systems** | Load comes from clients | The gateway generates it, unattended | The gateway needs a **governor per source**: max associations, max queries/minute, an optional time window ("nights only"), caps per run, and a **dry-run mode**. A two-year baseline is thousands of queries, so it needs throttling and must be resumable. |
| **Failure / restart** | The client retries | Nobody retries unless the gateway does | Persistent work queues and progress (SQLite), and idempotent jobs. A baseline interrupted in month 14 continues with month 15. |
| **Patient identity** | One source of truth | ARIA and PACS, both fed by the EHR (e.g. Epic) | **Assumed consistent:** the same patient ID (MRN) in both, so the PACS stage looks candidates up by ARIA's patient ID directly. No mapping. Safeguard: a PACS study whose Patient Name or Birth Date differs from ARIA's for the same ID is **flagged** on the candidate list and not retrieved. A wrong match would merge another patient's scans into the timeline, which is worse than a gap. |
| **Staleness** | Not the gateway's problem | The archive holds **copies** | Corrections at the source (patient merge, deleted series) do not propagate; DIMSE has no change notification. A periodic re-sweep (see §4) limits this, but the plan does not claim to keep copies in sync. |
| **Security / threat model** | Public multi-vendor test archive, third-party attackers only; archive browser without auth by choice | **Real patient data pulled from clinical systems** | *Prototype:* runs as a separate test instance; nothing is enforced. Built anyway, because it costs nothing: sources are chosen **by name from config only**, so a script never supplies a host or URL. *For the product:* every read path authenticated (DIMSE `accept_any_aet` is on by default, the archive browser is open without `[auth]`), with collectors refused otherwise, e.g. via the listener part of `atna_refusals`. Source credentials become a high-value secret, and the outbound connections are new trust boundaries, which needs a STRIDE section. |
| **Conformance** | DCS: responding SCP plus relaying SCU | The gateway initiates Q/R on its own | DCS: a new real-world activity "scheduled collection" (Q/R FIND, GET, MOVE as SCU; Storage SCP for the move listener). arc42: a new building block and ADR. |

**Verdict:** this is feasible, and most of the protocol code already exists. What is new is the orchestration: scheduler, baseline walker, queues, candidate list and governor. The other new parts are the rule API and the operational and security consequences above.

### 2. Rules: script or declarative?

The workflow above shows why the rules cannot be declarative. It extracts patients from results, derives treatment periods from two retrieved instances, hands a list from one system to another, and recognises a follow-up rhythm. A declarative rule language would have to grow into a programming language to express that.

**Proposed: Rhai**, like the plan 33 pipelines: the same engine limits and sandbox, the parameter declaration and the config-editor cards. The gateway provides the **mechanics** as script functions: time windows, month partitioning, queues, the candidate list, fetch, and progress. The script holds the **decisions**: who is a candidate, what counts as a follow-up pattern, and what to retrieve. A shipped example script implements exactly the workflow above, so a site starts from parameters, not code.

### 3. What gets retrieved

The timeline needs dates, modalities and descriptions, which C-FIND returns, plus a few small objects. It does not need every CT slice:

- **TMS:** the first and the last RTRECORD per treatment course give its period (Treatment Date (3008,0250) is in the instance, not a usual C-FIND key). Optionally the RTPLAN and RTSTRUCT, which are small.
- **PACS:** for studies in a follow-up pattern, either **one representative instance per image series** (enough for a thumbnail; QIDO counts in the archive are then partial) or the full series. The rule decides this through a parameter.
- **Later (optional, decision needed): remote catalog.** Series found but not retrieved are kept, and the archive's QIDO returns them with Instance Availability (0008,0056) = `NEARLINE` and Retrieve AE Title = the source. A retrieve request fetches them from the source on demand. This changes the archive's query and retrieve paths, so it is the last step.

### 4. Time-window queries: what to watch for

"Studies of the last hour" or "of the past 24 hours" is a small query, but it has three pitfalls. The gateway handles them, so scripts do not each have to:

- **Date and time are separate keys.** "Last hour" is `StudyDate = 20261209`, `StudyTime = 130000-140000`. A window that crosses midnight is **split into two queries** (`StudyDate = D1, StudyTime = 230000-` and `StudyDate = D2, StudyTime = -003000`). Combined date-time range matching is an optional extended negotiation that many SCPs, ARIA included, cannot be relied on to support.
- **The study date is when the data was acquired, not when it arrived.** DICOM has no "received at" key. A study acquired yesterday but sent to ARIA or the PACS today never falls in today's window. A plan approved days after the CT, or an imported external scan, is also missed. Therefore:
  - every window **overlaps** the previous one (default: the window plus 1× its length back, configurable);
  - results are **deduplicated** by UID in collector state, so the overlap costs only queries;
  - a configurable **re-sweep** (default: weekly, the last 30 days) catches the rest.
- **Treatment records do not move the study date.** During a course, ARIA adds a treatment record every day, often inside a study whose date is the start of the course or the plan date. A daily study-level window misses them. The incremental run therefore also re-queries the RTRECORD series of **patients with an open treatment period** (last record within N days) by `SeriesDate`, or at instance level if the source supports it. The candidate list knows which patients these are.

Whether ARIA's study and series dates behave as described is site-specific. Dry run (step 3) is how to check it before anything is retrieved.

### 5. Baseline, partitioning and result caps

Many PACS cap the number of C-FIND responses (500 or 1000 is common) and either truncate silently or return a failure status. This is the reason for month-by-month queries, and the gateway makes it generic:

- `ctx.partition(from, to, "month")` splits a range into windows, and the script queues one item per window. The progress of a baseline is then simply the queue's state: *month 14 of 24*.
- A source has `max_results`. When a query returns exactly that many results, or a refusal for too many matches, the gateway **splits the window in half and repeats** (down to one day, then by StudyTime) and logs it. The script sees the complete result. Month-by-month partitioning is then only a load-spreading choice, and a busy month cannot silently lose studies.

## Design

### Configuration

```toml
[[sources]]
name              = "aria"
kind              = "dimse"            # or "dicomweb"
host              = "aria-dicom.example"
port              = 51402
calling_ae_title  = "GATEWAY"
called_ae_title   = "VMSDBD"
retrieve          = "move"             # "get" | "move"; dicomweb: WADO-RS
max_connections   = 2
max_queries_per_minute = 60
max_results       = 500                # responses after which a window is split
window            = "19:00-06:30"      # optional; outside it, jobs wait

[[sources]]
name = "pacs"
# …

[[collectors]]
name     = "rt-followup"
script   = "collectors/rt_followup.rhai"
files    = "collectors/files"          # optional, as for pipelines
schedule = "daily 02:00"               # or "1h", "15m"
enabled  = true
dry_run  = true                        # query and log only; retrieve nothing
max_instances_per_run = 20000
max_bytes_per_run     = "20 GiB"
params   = { tms = "aria", pacs = "pacs", baseline_months = 24, followup_days = 90 }

[collectors.queues]                    # per-queue workers; 1 = strictly one after the other
months     = 1
patients   = 2
candidates = 1
```

`sources` is a top-level table, not part of `[backend]`. **Proposed:** collectors require `[backend] mode = "archive"` for now, because dedup (`ctx.archive_has`) and the catalog need a local archive.

C-MOVE sources use the move listener of the DIMSE client (`dimse/scu/move_listener.rs`), which routes sub-operations by Move Originator Message ID. Its port and AE must be configured as a move destination on the remote system.

### Lifecycle of a collector

A collector has two phases. The gateway tracks them, so the UI can show them and an operator can restart them:

| Phase | Hook | Trigger |
|---|---|---|
| **Baseline** | `fn on_baseline(ctx)` | Once, when the collector is first enabled; again when an operator presses **Rebuild baseline** |
| **Incremental** | `fn on_schedule(ctx, window)` | On every scheduled run (`window` = `#{ from, to }`, overlap already applied) and on **Run now** |

At the start of the baseline the gateway records **T0**. The baseline covers everything up to T0, and the first incremental window starts at T0. Incremental runs may already happen during a long baseline, so nothing arriving in the meantime is lost. Both phases mostly just put items on queues. The actual work is done in:

| Hook | When |
|---|---|
| `fn on_item(ctx, queue, item)` | For every queued item, with the per-queue worker count from config |
| `fn on_retrieved(ctx, ds)` | Optional: every retrieved instance before it is stored. It may change the instance, like `on_receive` in pipelines. No patient-ID mapping is planned (IDs are assumed consistent) |
| `fn parameters()` | As in pipelines |

### Script functions

| Function | |
|---|---|
| `ctx.find(source, level, keys)` → array of maps | C-FIND / QIDO-RS through the source's governor. The complete result, with window splitting on the result cap (§5). |
| `ctx.find_window(source, level, keys, window)` | The same, for a `#{from, to}` date-time window: builds the date and time ranges and splits at midnight (§4). |
| `ctx.partition(from, to, unit)` → array of windows | `"month"`, `"week"`, `"day"`. |
| `ctx.fetch(source, uids)` → array of datasets | Retrieves a few instances **and returns them** to the script (they are stored too). This is how the first and last RTRECORD give a treatment period. Capped in count and size; blocks the hook. |
| `ctx.retrieve(source, level, uids)` | **Enqueues** a retrieve job (study, series or instance list) without waiting. Instances already in the archive are skipped. In dry run, only logged. |
| `ctx.queue(name, key, item)` | Puts `item` (a map) on queue `name`, deduplicated by `key`. Failed items are retried with backoff. |
| `ctx.list_get/set/remove(list, key[, value])`, `ctx.list_keys(list)` | **Named persistent lists**, e.g. `candidates` → `PatientID → #{ name, periods: [...], pattern, last_checked }`. The UI shows them as tables (see below). |
| `ctx.seen(key)` → bool | Remembers `key` (with expiry) and says whether it was already seen: dedup for overlapping windows. |
| `ctx.archive_has(level, uid)`, `ctx.archive_count(series_uid)` | Local lookups. |
| `ctx.state_get/set/remove` | Free key/value per collector. Shares one implementation with plan 34; whichever is built first provides it. |
| `days_between(a, b)`, `add_days(d, n)`, `parse_da(s)` | Date helpers for period and interval logic. |
| `ctx.params`, `print`, `debug` | As in pipelines. |

### Sketch: the workflow from the motivation

```rhai
// ── TMS: baseline and incremental ────────────────────────────────────────
fn on_baseline(ctx) {
    let to = ctx.baseline_t0();
    for w in ctx.partition(add_days(to, -30 * ctx.params.baseline_months), to, "month") {
        ctx.queue("months", w.from, w);
    }
}

fn on_schedule(ctx, window) {
    ctx.queue("months", window.from, window);              // the same work as one baseline month
    for pid in ctx.list_keys("candidates") {               // courses still running: §4
        if open_period(ctx.list_get("candidates", pid)) { ctx.queue("patients", pid, #{ pid: pid }); }
    }
}

fn on_item(ctx, queue, item) {
    switch queue {
        "months"     => tms_month(ctx, item),
        "patients"   => tms_patient(ctx, item.pid),
        "candidates" => pacs_patient(ctx, item.pid),
    }
}

fn tms_month(ctx, w) {
    for st in ctx.find_window(ctx.params.tms, "STUDY", #{ PatientID: "", StudyInstanceUID: "" }, w) {
        if !ctx.seen(st.StudyInstanceUID) { ctx.queue("patients", st.PatientID, #{ pid: st.PatientID }); }
    }
}

fn tms_patient(ctx, pid) {
    let records = [];                                      // every RTRECORD instance of the patient
    let who = ();                                          // name + birth date, for the PACS cross-check
    for st in ctx.find(ctx.params.tms, "STUDY", #{ PatientID: pid, PatientName: "", PatientBirthDate: "", StudyInstanceUID: "" }) {
        who = #{ name: st.PatientName, birth: st.PatientBirthDate };
        for se in ctx.find(ctx.params.tms, "SERIES", #{ StudyInstanceUID: st.StudyInstanceUID, Modality: "RTRECORD", SeriesInstanceUID: "" }) {
            records += ctx.find(ctx.params.tms, "IMAGE", #{ StudyInstanceUID: st.StudyInstanceUID,
                                SeriesInstanceUID: se.SeriesInstanceUID, SOPInstanceUID: "", InstanceNumber: "", ContentDate: "" });
        }
    }
    if records.is_empty() { return; }
    sort_by_date_then_number(records);
    let ends = ctx.fetch(ctx.params.tms, [records[0], records[-1]]);   // stored, and returned to us
    let periods = treatment_periods(ends, records);       // gaps > N days split courses
    ctx.list_set("candidates", pid, #{ who: who, periods: periods, pattern: (), mismatch: (), last_checked: () });
    ctx.queue("candidates", pid, #{ pid: pid });           // hand over to the PACS stage
}

// ── PACS: one candidate after the other (queue workers = 1) ──────────────
fn pacs_patient(ctx, pid) {
    let c = ctx.list_get("candidates", pid);
    let studies = [];
    for w in ctx.partition(first_period_start(c), today(), "month") {
        studies += ctx.find_window(ctx.params.pacs, "STUDY", #{ PatientID: pid, PatientName: "", PatientBirthDate: "",
                                                                StudyInstanceUID: "", ModalitiesInStudy: "" }, w);
    }
    let odd = studies.filter(|s| !same_patient(c.who, s));   // IDs are shared via the EHR; this only catches errors
    if !odd.is_empty() {
        c.mismatch = odd.map(|s| s.StudyInstanceUID);
        ctx.list_set("candidates", pid, c);
        return;                                            // flagged in the UI, nothing retrieved
    }
    let after = studies.filter(|s| parse_da(s.StudyDate) > last_period_end(c));
    c.pattern = followup_pattern(after, ctx.params.followup_days);    // e.g. #{ interval_days: 91, count: 6, regular: true }
    c.last_checked = today();
    ctx.list_set("candidates", pid, c);
    if c.pattern.regular {
        for s in after { retrieve_representative(ctx, ctx.params.pacs, s); }
    }
}
```

`treatment_periods`, `followup_pattern`, `open_period` and `retrieve_representative` are plain script functions in the shipped example. For instance, `followup_pattern` computes the gaps between consecutive study dates, takes their median, and calls the series regular if most gaps lie within ±35 % of the median. They are deliberately script code, because each site will tune them.

The PACS stage queries one month at a time **per patient**. A single patient-level query is usually small enough, and `max_results` splitting guards against the rest. Month windows remain available for PACS that reject open-ended queries or are slow on them.

### Execution

- **Scheduler:** one Tokio task per enabled collector. `"1h"` runs on the hour, `"daily 02:00"` at that local time. Runs never overlap: a run that is due while the previous one is still running is skipped and logged.
- **Hooks** run on `spawn_blocking` with the pipeline engine limits. `ctx.find` / `ctx.fetch` bridge to async with `Handle::block_on`. The operation limit is per hook call, so a long baseline is many short calls, never one long one.
- **State:** one SQLite database per collector, by default next to the config. Tables: `meta` (phase, T0, last window), `state`, `seen`, `list_entry(list, key, value)`, `queue_item(queue, key, payload, status, attempts, next_try, error)`, `retrieve_job`, `run(id, kind, started, finished, counts, error)`.
- **Workers:** per queue, as configured. `1` gives "one after the other", in insertion order. Every source call passes the **source governor**: a process-wide object per source with a semaphore, a rate limit and a time window, shared by all collectors. Outside the window, queue items wait; they do not fail.
- **Store:** retrieved instances → (`on_retrieved`) → `backend.store`, on the same path the SCP uses. Audit actor `collector:<name>`; perf records and outbound associations tagged with the collector.
- **Caps:** reaching `max_instances_per_run` / `max_bytes_per_run` pauses the collector's retrieve jobs until the next run, and the UI shows it.

## Web UI

A new admin tab, **Collectors**:

- **One card per collector:**
  - phase: baseline with progress (*months queue 14 / 24, patients 312 done / 40 pending*), or incremental;
  - last and next run, and the last window, e.g. *08.12. 02:00 – 09.12. 02:00 + 24 h overlap*;
  - counts: queries, new studies, fetched / retrieved instances and bytes, skipped as present, errors;
  - buttons **Run now**, **Pause/Resume**, **Dry run on/off**, **Rebuild baseline** (with confirmation).
- **Lists:** each named list as a sortable table. For `candidates`: patient, treatment periods, follow-up pattern (interval, count, regular), a **mismatch** flag with the offending PACS studies, last checked, and **Re-check**, which re-queues the patient. This view shows directly what the collection has found, even before the browser does.
- **Queues:** pending, failed, done (recent), with the failure reason; **Retry** and **Drop** per item and for all failed items.
- **Run history:** the last N runs, each with the log lines it produced.
- **Sources:** governor state per source: associations in use, queries in the last minute, inside or outside the window, window splits caused by the result cap, last error, and an echo button.

Config editor: **Sources** and **Collectors** cards, built like the pipeline cards (script compile check, parameter form from `parameters()`, queue worker counts). Script *editing* in the browser is not included; scripts stay files.

The DICOM Browser needs nothing new. The first and last RTRECORDs and the follow-up studies are ordinary archive content, and the changes feed (plan 16) tells it when something arrived.

## Steps

1. **Sources + governor.** `[[sources]]` config, one `Backend` client per source, the governor (connections, rate, window), echo per source, and the source list in the UI.
2. **Queries.** `ctx.find` with result-cap splitting, `ctx.find_window` with the midnight split, `ctx.partition`, and the date helpers. Unit tests for the window and range logic.
3. **Collectors in dry run.** Scheduler, lifecycle (baseline with T0, then incremental with overlap and re-sweep), queues with worker counts, lists, `seen`, state, SQLite per collector. Retrieves are logged, not done. This is already useful: run the baseline against ARIA and look at the candidate list.
4. **Retrieve.** `ctx.fetch` and `ctx.retrieve` (C-GET, C-MOVE via the listener, WADO-RS), dedup against the archive, the store path with audit, perf and changes, the caps, and retry with backoff.
5. **Web UI.** The Collectors tab (phases and progress, lists, queues, history, sources) and the config-editor cards.
6. **Patient cross-check.** The `same_patient` helper: name compared case- and caret-insensitively (`DOE^JOHN` = `Doe^John^^`), birth date exactly, an empty value on either side counts as no contradiction. Mismatches go to the candidate's `mismatch` field and the UI. No ID mapping.
7. **Example script + docs.** `pipelines/examples/collect_rt_followup.rhai` implementing the workflow above, with parameters for the baseline length, follow-up interval and tolerance, and retrieve depth. A short manual chapter and an arc42 building block. STRIDE and the DCS are left to the product.
8. **(Optional, decision needed) Remote catalog.** Series found but not retrieved are returned by QIDO as `NEARLINE` and retrieved from the source on demand.

## Tests

- Unit:
  - window building, including the midnight split and overlap;
  - partitioning, and splitting at the result cap down to day and time;
  - the governor (rate, window, semaphore);
  - queue deduplication, ordering with one worker, and backoff;
  - the lifecycle around T0.
- Integration: `dcmqrscp` as both TMS and PACS stand-in, loaded with synthetic RTRECORD series and follow-up studies on a three-month rhythm (a small generator in `tools/`). A second gateway instance as a DICOMweb source. Check that:
  - the baseline produces the expected candidates and patterns;
  - a restart in the middle of the baseline resumes it;
  - a second incremental run retrieves nothing new;
  - a forced `max_results` splits the window without losing studies;
  - a PACS study with the same ID but a different birth date is flagged and not retrieved.
- Live against ARIA / a real PACS: Christof, in dry run first (step 3), to check how ARIA's study and series dates behave (§4).

## What the prototype should find out

The point of the prototype is what it teaches the product. Record the answers in this section as testing goes:

- How ARIA's StudyDate / SeriesDate behave for RT data: do new treatment records move any date a query can see? (§4)
- Which query levels and keys ARIA and the PACS actually support (instance-level C-FIND, `ModalitiesInStudy`, combined date-time matching), and their result caps.
- C-GET or C-MOVE per source, and the throughput a source tolerates without complaints (queries/minute, associations).
- How long a two-year baseline takes, and how many queries and bytes it costs.
- How often late arrivals occur outside the overlap window, i.e. whether the re-sweep is needed.
- How well the follow-up pattern heuristic separates real follow-up from unrelated imaging, and which parameters matter.
- Whether "first and last RTRECORD" is enough for the timeline, or whether the plan/fractions are needed.
- Whether the Rhai API is the right cut for the product: what scripts had to work around.

## Open decisions

| # | Question | Proposal |
|---|---|---|
| 1 | Rules in Rhai or declarative | **Decided:** Rhai; the gateway provides windows, partitioning, queues, lists, fetch and progress |
| 2 | Sink: archive only, or any backend | **Decided:** archive only for now. Forwarding (storing to a DICOMweb/DIMSE backend, or a second hop) may come later; the store call already goes through `BackendTrait`, so it is a matter of dropping the archive requirement and replacing `ctx.archive_has` with a sink-side check |
| 3 | Which instance collects, and does the gateway enforce closed read paths | **Decided:** no enforcement. Plan 48 is a **test prototype**; its lessons go into a new product, which has to settle this itself (see the security row in §1). The test instance runs separately from the public test archive |
| 4 | Schedule syntax | **Decided:** `"15m"` / `"1h"` intervals and `"daily HH:MM"`; no cron |
| 5 | Overlap and re-sweep defaults | **Decided:** overlap = 1× the window; re-sweep weekly over 30 days; tune after the dry run against ARIA |
| 6 | Patient ID mapping between ARIA and PACS | **Decided:** none, IDs are consistent via the EHR. Only the name/birth-date cross-check; revisit if a site's PACS is not fed by the same EHR |
| 7 | Remote catalog (step 8) | **Decided:** decide after steps 1–6 have run against real sources |
