# Plan 47 — IHE-RO validation of archived objects

> *Status: **planned 2026-11-21**, not built. The validator's interface is
> not known yet (most likely a CLI tool). Steps 1–3 do not depend on it and
> can be built first; step 4 waits for the tool. Decisions marked **open**
> are settled once the tool is available (see [Step 0](#0-spike-with-the-tool)).*

## Context

An IHE-RO validation tool is about to become available for the **BRTO,
TPPC, MRRO, DRRO, CDEB and HDSS** profiles. The archive is a public
multi-vendor test archive: vendors store RT objects and other vendors retrieve them. Being able to see
whether a vendor's objects conform to the profile they claim is worth having
right where the objects are stored.

Three things have to be settled:

1. **Trigger** — how the validator learns that something needs validating.
2. **Retrieval** — how it gets the objects.
3. **Results** — where the result goes, and how the DICOM Browser (and the
   archive browser) shows it.

What exists today:

| Building block | State | Relevance |
|---|---|---|
| `{mount}/changes` (plan 16) | built; durable cursor, `level=instance\|patient` | a pull trigger for an *active* validator |
| FHIR `Subscription` (rest-hook) | built; R4, `ImagingStudy?…` criteria; only when `[fhir]` is configured | a push trigger |
| FHIR resources | **read-only** `Patient`, `ImagingStudy` | no place to write results today |
| Rhai pipelines (plan 33) | DIMSE SCP only, on dedicated AE titles; **sandboxed: no process exec, no network** | not used for validation (see below) |
| WADO-RS, C-GET | built | retrieval for an external validator |
| Archive files on disk | built | cheapest input for a local CLI |
| mTLS client identities, JWT (plans 13, 31) | built | authenticating an active validator |
| ATNA audit (plans 43/44) | built | retrievals by the validator get audited like any other |

## Comments on the proposed ideas

**Validate the object set, not single instances.** IHE-RO profiles are about
how objects reference each other: an RT Dose references an RT Plan, which
references an RT Structure Set, which references a CT series. A spatial
registration (MRRO) references two frames of reference. Calling the
validator per instance, with study/series/SOP UIDs, as the instances come
in, gives false "referenced object missing" findings while a study is still
being stored, and runs the validator N times for one study. The trigger
should be **"this study has been quiet for _n_ seconds"** (a *settled*
study), carrying the study UID and the list of instances that changed. The
validator re-runs on the whole study and the new result **replaces** the
previous one.

**References can leave the study.** Registration and some planning
workflows refer to images in other studies (same patient, linked by Frame
of Reference UID). The validator then needs a query interface (QIDO-RS or
C-FIND) besides retrieval, or the gateway hands it the patient's studies
that share the frame of reference. **Open**: what the tool expects.

**Pipelines can't call a CLI, and shouldn't.** Rhai scripts are sandboxed on
purpose (plan 33, STRIDE): giving a script a `run()` function turns every
script into a way to execute commands. Pipelines also only see instances
that arrive by C-STORE on a pipeline AE title, so a study stored with
STOW-RS would never be validated. Pipelines therefore play no part in
validation, neither by calling a tool nor by queueing a job for it.

**A DICOM SR as the result changes the test data.** On a test archive the
studies are the thing under test. An SR series added to a vendor's study
is passed on to every vendor that retrieves the study afterwards, which may
not expect it (a BRTO Consumer receiving an SR it never asked for). It also
lands in `/changes` and triggers another validation (a loop to guard
against). There is no standard SR template for conformance findings, so it
would be a private template that only our own tools can read. SR is useful
as an *export* ("give me the result as a DICOM object"), not as the
primary store.

**FHIR: `Observation` is the right resource.** A validation result is a
determination about a subject, which is what `Observation` is for:

| Resource | Fit |
|---|---|
| **`Observation`** (chosen) | `code` = the profile checked (local CodeSystem, e.g. `…/ihe-ro-validation#BRTO`); `status` `final`/`amended`; `subject` → Patient; `focus` and `derivedFrom` → `ImagingStudy`; `valueCodeableConcept` pass/warn/fail; one `component` per finding (rule code, message, `interpretation` as severity); `issued`; `device` → the validator and its version. Searchable by `focus`/`subject`/`code` |
| `DocumentReference` | for the validator's **full native report** (HTML/JSON/PDF as `attachment`), referenced from `Observation.derivedFrom` — only if the native report is worth keeping |
| `OperationOutcome` | is the response to an operation (e.g. `$validate`), not a stored record |
| `DetectedIssue` | meant for clinical issues with a patient's care; misleading here |
| `Basic` | works, but nobody can read it without our own documentation |

The FHIR frontend is a read-only view of the archive. Accepting FHIR writes
adds a second write path, parsing and validation of arbitrary
`Observation`s, and a FHIR store. It is simpler to keep **one result store
in the gateway** with a small native API and show it in FHIR as read-only
`Observation`s, like `ImagingStudy` is shown from DICOM.

## Other ideas

- **A `StudySettled` change type** in `/changes` (or `level=study`): every
  consumer gets the debounced trigger, not just the validator. The DICOM
  Browser profits too: today it refreshes on every instance.
- **A `ValidationResult` change type**, so the DICOM Browser learns that a
  result arrived without polling the result API.
- **Validate on demand**: a *Validate* button in the archive browser (and
  later in the DICOM Browser) for a study or patient, with a profile to
  choose. At a test event this is what people will use: store, press,
  read the result. The automatic trigger is then a convenience.
- **Validator as a DICOM SCP**: if the tool turns out to be a listening
  service, the gateway can push a copy with C-STORE on settle (existing
  push code). It needs no retrieval logic and no credentials on the
  validator's side. Only worth doing if the tool comes that way.
- **Hand files to a CLI instead of UIDs.** A CLI on the same machine as the
  archive does not need to retrieve anything: the gateway copies the
  study's files into a temporary folder (or the archive backend gives the
  paths read-only) and passes the folder. No network, no token, no WADO
  client in the tool. For a non-archive backend the gateway retrieves into
  that folder first.

## Options

### A — Active validator polls `/changes`

The validator is a service. It keeps a cursor, debounces per study itself,
retrieves over WADO-RS (or C-GET), and posts the result to the gateway.

```mermaid
sequenceDiagram
    autonumber
    participant M as Vendor (SCU / STOW)
    participant G as Gateway (archive)
    participant V as Validator service
    participant B as DICOM Browser

    M->>G: C-STORE / STOW-RS (CT, RTSTRUCT, RTPLAN, RTDOSE)
    G->>G: append NewInstance to change log
    loop every few seconds
        V->>G: GET /dicom-web/changes?since=seq (mTLS / JWT)
        G-->>V: changes[], last
    end
    V->>V: group by study, wait until quiet for n s
    V->>G: QIDO-RS series/instances of study (and same-FoR studies)
    V->>G: WADO-RS GET /studies/{uid}
    G-->>V: multipart DICOM
    V->>V: validate against BRTO / TPPC / …
    V->>G: PUT /dicom-web/validations/{study}/{profile} (JSON result)
    G->>G: store result (replaces previous), audit, append ValidationResult change
    B->>G: GET /changes → ValidationResult
    B->>G: GET /validations?study={uid}
    G-->>B: result → badge on study
```

*For*: needs nothing new in the gateway except the result API; the validator
recovers after downtime from its cursor; validator and archive can run on
different machines. *Against*: the tool must be a daemon (a CLI needs a
wrapper we write); it needs credentials and a WADO client; debouncing is
done in every consumer.

### B — Push via FHIR Subscription

```mermaid
sequenceDiagram
    autonumber
    participant M as Vendor
    participant G as Gateway (archive + FHIR)
    participant V as Validator service

    V->>G: POST /fhir/Subscription (criteria ImagingStudy?…, rest-hook endpoint)
    M->>G: C-STORE / STOW-RS
    G->>V: POST notification (ImagingStudy) — per stored instance
    V->>V: debounce per study
    V->>G: WADO-RS GET /studies/{uid}
    V->>V: validate
    V->>G: PUT /dicom-web/validations/{study}/{profile}
```

*For*: no polling. *Against*: only with `[fhir]` configured; the validator
needs an inbound HTTP endpoint reachable from the gateway; notifications
are lost when the validator is down (no cursor); still one notification per
instance. **Not recommended** over A: same retrieval, weaker delivery.

### C — The gateway runs a CLI validator (recommended if the tool is a CLI)

A *validation runner* in the gateway consumes the internal change stream
(the same source as `/changes`), debounces per study, and runs a configured
command. The command comes from the TOML configuration, never from a
script or a request.

```mermaid
sequenceDiagram
    autonumber
    participant M as Vendor
    participant G as Gateway (archive)
    participant R as Validation runner (in gateway)
    participant T as Validator CLI (child process)
    participant B as DICOM Browser

    M->>G: C-STORE / STOW-RS
    G->>R: stored event (study, series, sop)
    R->>R: per-study timer: settled after n s quiet
    R->>R: copy study files to temp dir (archive) or retrieve them (other backend)
    R->>T: spawn: iherovalidate --profile BRTO --in /tmp/job-17 --out result.json
    Note over R,T: no shell, argv only, timeout, concurrency limit, output size limit
    T-->>R: exit code + result.json (or stdout)
    R->>R: parse result, delete temp dir
    R->>G: store result (replaces previous), audit, ValidationResult change
    B->>G: GET /validations?study={uid}
    G-->>B: result
```

Variant **C′**: pass UIDs instead of files (`--study 1.2… --wado https://…
--token-file …`), if the tool can only retrieve by itself. Then the runner
issues a short-lived token for the call and the tool retrieves over WADO-RS
as in A.

*For*: works with a plain CLI; no credentials and no network for the tool
in the file variant; the gateway debounces once; results arrive through the
same store as A. *Against*: the gateway runs a process (a configured
command line is a privilege — see [Security](#security)); the tool runs on
the gateway machine.

### Reading results back

```mermaid
sequenceDiagram
    autonumber
    participant U as User
    participant B as DICOM Browser / archive browser
    participant G as Gateway

    U->>B: open patient
    B->>G: QIDO-RS studies
    B->>G: GET /dicom-web/validations?patient={id}
    G-->>B: [{study, profile, verdict, findings, validator, time}]
    B-->>U: badge per study (pass / warn / fail), findings on click
    opt FHIR client
        U->>G: GET /fhir/Observation?focus=ImagingStudy/{id}
        G-->>U: Observation (projected from the same store)
    end
    opt DICOM export
        U->>G: GET /dicom-web/validations/{study}/{profile}/sr
        G-->>U: Comprehensive SR (private template), not stored in the study
    end
```

## Recommendation

Build the gateway side so that **every trigger ends in the same result
store**:

1. A **result store and API** (step 1) — needed by every option.
2. A **`StudySettled`** change (step 2) — useful beyond validation.
3. The **on-demand** button (step 3).
4. Once the tool is here: option **C** if it is a CLI, option **A** if it is
   a service (then nothing else is needed in the gateway). B only if the
   tool insists on push.
5. FHIR `Observation` view and SR export only when someone asks for them.

## Decisions

1. **One result per (study, profile)**; a new run replaces the old one; the
   previous result is kept as history (last _k_ runs) for "it passed
   yesterday".
2. **Results are not DICOM objects in the study.** Stored in the gateway's
   SQLite database (archive DB, new table `validation_results`), JSON
   findings column. SR is an export.
3. **Trigger is the settled study**, default 30 s quiet, configurable. A
   study that changes again during a run is run again afterwards (one
   pending re-run per study, not a queue of them).
4. **Profile selection** — **open**, in this order of preference: (a) the
   tool detects applicable profiles itself from the SOP classes present;
   (b) the `profiles` list of the configured validator (run all of them);
   (c) chosen on demand. All three can coexist.
5. **Result format** — the gateway defines its own minimal JSON (below)
   and the runner maps the tool's output to it. Until we see the tool's
   output this is a draft.
6. **Visibility**: a result is visible to whoever may read the study. On
   the public archive that means every vendor sees every vendor's
   findings, exactly as they see the objects. **Open**: confirm that is
   wanted at test events.

Draft result document:

```json
{
  "study_instance_uid": "1.2…",
  "profile": "BRTO",
  "verdict": "fail",                    // pass | warn | fail | error (tool failed)
  "validator": { "name": "…", "version": "…" },
  "started": "2026-11-21T10:15:00Z",
  "finished": "2026-11-21T10:15:04Z",
  "instances": ["1.2…", "…"],           // what was validated
  "findings": [
    { "severity": "error", "rule": "BRTO-RTDOSE-REF-PLAN",
      "message": "Referenced RT Plan not found",
      "sop_instance_uid": "1.2…", "tag": "300C0002" }
  ],
  "report": { "content_type": "text/html", "ref": "…" }   // optional native report
}
```

## Steps

### 0. Spike with the tool

When the tool arrives, run it on a BRTO sample set by hand and write down:
input (files / folder / UIDs + URL / DICOM SCP), how it learns the profile,
output (format, stdout or file), exit codes, runtime on a typical RT study,
whether it follows references across studies, and whether it needs a
query interface. This settles Decisions 4 and 5 and picks A, C or C′.

### 1. Result store and API

- `validation_results` table in the archive DB: study UID, patient ID,
  profile, verdict, validator name/version, times, findings JSON, optional
  report blob; history table or `superseded` flag.
- `PUT {mount}/validations/{study}/{profile}` (write, needs an identity
  with a new `validation` permission: mTLS identity from plan 31 or JWT
  scope), `GET {mount}/validations?study=…|patient=…`, `GET …/{study}/{profile}`,
  `DELETE` (admin). Size limit on the body (findings capped, e.g. 1 MB).
- A deleted study (DICOMweb DELETE, patient reconciliation) deletes its
  results.
- `ValidationResult` entry in the change log.
- Audit: writing a result is a *DICOM Instances Accessed* / *Update*-type
  record with the validator's identity (plan 43).
- Document as a private extension in `doc/dcs/`, like `/changes`.

### 2. `StudySettled` change

- Per-study quiet timer fed by the stored events; emits `StudySettled`
  with the instances added since the last settle. Bounded number of open
  timers.
- `/changes?type=StudySettled` (or `level=study`) — adjust the wire contract
  in plan 16 and in dicom-browser plan 41 together.

### 3. On-demand validation

- Archive browser: *Validate…* on a study/patient (profile picker), result
  badge and findings in the detail pane; served from step 1.
- `POST /api/validate` enqueues a job for the runner (step 4); without a
  runner configured the button is hidden.

### 4. Validation runner (option C), after step 0

```toml
[validation]
settle_seconds = 30
max_parallel   = 2
timeout_seconds = 300
input = "files"            # files | dicomweb
[[validation.validators]]
name    = "ihe-ro"
command = ["/opt/iherovalidate/bin/iherovalidate", "--profile", "{profile}",
           "--in", "{dir}", "--out", "{result}"]
profiles = ["BRTO", "TPPC", "MRRO", "DRRO", "CDEB", "HDSS"]
```

- Placeholders filled in per argument, never through a shell; UIDs and
  profile names checked against strict character sets before use.
- Child gets an empty environment plus what is configured, a temp dir it
  owns, timeout and kill; stdout/stderr captured with a size cap and
  logged on failure; exit codes mapped to `verdict = error`.
- Jobs and their state in the Performance tab / a small Validation view
  in the admin UI (queued, running, last run, last error).
- Restart: pending jobs are rebuilt from studies without a current result
  that changed since their last result (no separate job persistence).

### 5. Read views (when asked for)

- FHIR `Observation` search/read projected from the store (`focus`,
  `subject`, `code`), added to the CapabilityStatement.
- SR export endpoint, built on demand, not stored in the study.

### 6. DICOM Browser

Separate plan in the dicom-browser repository: consume `ValidationResult`
from `/changes`, show a badge per study, findings on click.

### 7. Docs

DCS (private extension, FHIR Observation), manual chapter *Validation*,
configuration reference, STRIDE entry for the runner and the result API,
arc42 ADR (results outside the DICOM data; runner command from config
only).

## Security

- **The runner executes a configured command.** That is a new privilege.
  The command must not be editable through the web config editor (it
  would turn admin-UI access into code execution on the host — compare
  the DNS-rebinding finding, STRIDE item 17). Read-only display in the
  editor; changed in the file only.
- **Validator input is untrusted.** The tool parses objects stored by
  third parties; it runs as the gateway's user with a temp dir and a
  timeout. Running it under a separate user or in a container is better;
  document how.
- **Results are untrusted text** from the validator; escape everywhere
  (archive browser, admin UI).
- **Write access** to results only for identities with the `validation`
  permission; a vendor must not be able to mark their own study as passed.
- **Loop guard**: results are not DICOM, so they don't trigger validation.
  If SR export is ever stored back, the runner ignores its SOP class /
  series.

## Verification

1. Store a complete BRTO set in parts over 60 s: exactly one run after the
   last part plus `settle_seconds`; a part arriving during the run causes
   one more run.
2. A failing tool, a hanging tool (timeout), a tool writing 100 MB to
   stdout: `verdict = error`, gateway unaffected, temp dir removed.
3. `PUT` without the permission → 403; with it → stored, audited,
   `ValidationResult` in `/changes`.
4. Deleting the study removes its results.
5. Real tool on the vendor test sets from the next event. *Needs the tool.*

## Open

- The tool's interface (Step 0) — decides A vs C/C′.
- Profile selection (Decision 4).
- Visibility of results between vendors (Decision 6).
- Cross-study references: does the tool query, or does the gateway pass
  the related studies?
- Native report storage (DocumentReference) — only if the tool produces
  something worth keeping beyond the findings.
