# Plan 15 — Private SOP Classes across the DIMSE frontend and backend

> *Status: implemented 2026-09-15 (steps 1–4, 6–8; step 5 is plan 21's). A late
> C-CANCEL-RQ is ignored rather than aborted, and the push supplementary
> association is opened in src/push.rs so C-MOVE originator fields survive.
> Facts refreshed 2026-09-15 against
> `improve-gateway-performance`. §4 (outbound C-GET proposal) is superseded by
> plan 21; the `[dimse_client] extra_sop_classes` key defined here is still
> needed there. Land this plan before plan 21.*

## Motivation

A site sending a **private** (vendor-defined) storage SOP Class to the DIMSE
frontend gets its presentation context rejected, and the instance never
arrives. DICOMWeb has no equivalent problem — STOW-RS carries no association
negotiation, so a private class flows through the HTTP frontend today without
anyone noticing.

The asymmetry is not in the gateway's data path. Everything behind negotiation
is already indifferent to the SOP Class UID: the SCP dispatches on the DIMSE
command field, the C-STORE handler passes `AffectedSOPClassUID` straight to the
backend, and the archive synthesises a Part-10 meta group from whatever UID
arrived. The rejection happens in exactly one place — the fixed list of
abstract syntaxes handed to `ServerAssociationOptions`.

The same list also decides what a DIMSE peer can **retrieve** by C-GET: the
requester's storage contexts travel on its C-GET association, so a class the
acceptor refuses cannot be sent back to it (see *Archive mode* below).

Goal: a private storage SOP Class can traverse the gateway in every direction
the receiving side is willing to support, with the negotiation policy under
operator control rather than hard-coded.

---

## Current state — what already works, and what blocks

### Inbound (DIMSE frontend) — blocked at one line

`handle_connection` builds the acceptor from a fixed set: the six Q/R models
plus Verification, plus the 89 entries of `STORAGE_SOP_CLASSES`
(src/dimse/scp/handler.rs:125-142, src/dimse/mod.rs:90). dicom-ul compares
each proposed abstract syntax against that list and answers
`AbstractSyntaxNotSupported` for anything absent
(dicom-ul-0.10.0/src/association/server.rs:928-935). The association still
establishes; only the private context is refused.

Behind that line, nothing else needs changing:

* `receive_message` / `dispatch` route on **command field**, never on SOP Class
  (src/dimse/scp/pdu.rs:109-116).
* `handle_cstore` copies `cmd.affected_sop_class` into `InstanceData` and hands
  it to the backend unvalidated (src/dimse/scp/cstore.rs:30).
* `GatewayRoleNegotiation` echoes the proposed SCU/SCP roles for *any* SOP
  Class (src/dimse/scp/handler.rs:170-185), so C-GET sub-operation contexts for
  a private class would get their SCP role confirmed correctly. A test pins
  this for a standard class (src/dimse/scp/handler.rs:1247).
* The archive builds the Part-10 header from the arriving UID
  (src/archive/ingest.rs:68); `sop_class_uid` is a plain TEXT column with no
  constraint (src/archive/schema.rs:21).
* The DICOMweb backend forwards the class verbatim
  (src/dicomweb/part10.rs:53).

### Archive mode — same acceptor, and it gates retrieval too

`backend.mode = "archive"` and the shared archive mode run the same
`handle_connection` (src/main.rs:346-356, :403-427), so everything above
applies unchanged. The archive itself has no SOP Class checks anywhere. Two
consequences for a class outside the list:

* **C-STORE into the archive** is refused at negotiation, as above.
* **C-GET from the archive** fails even for an instance that is stored (e.g.
  one that arrived via STOW-RS). The sub-operation looks up an accepted context
  on the requester's association (`find_presentation_context`,
  src/dimse/scp/pdu.rs:133-157); the acceptor refused that context, so the
  sub-operation fails with "No presentation context for SOP class …"
  (src/dimse/scp/cget.rs:187-188) and is counted as failed. When every
  sub-operation fails, the final status is `0xC000`, otherwise `0xB000`
  (src/dimse/scp/cget.rs:153-159).

The archive's **outbound** side needs nothing from this plan: push and C-MOVE
propose exactly the classes the database holds for the scope
(`list_sop_classes`, src/archive/retrieve.rs:59-67), private ones included. It
never reaches the 128-context ceiling as acceptor either — only a proposal can
exceed it.

### Inbound — the only lever dicom-ul offers is blunt

The `Negotiation` trait exposes `extended_negotiation` and `negotiate_roles`
only (dicom-ul-0.10.0/src/association/server.rs:115-280). There is **no
per-UID callback for abstract-syntax acceptance**. The sole knob is
`.promiscuous(true)` (ibid.:708-712), which accepts *every* proposed abstract
syntax. The ephemeral C-MOVE sub-SCP already uses it
(src/dimse/scu/cmove.rs:228), which is why private classes arriving via
C-MOVE from an upstream PACS work today.

Enabling it on the frontend also accepts services the gateway does not
implement, and two of those degrade badly:

* **Modality Worklist C-FIND.** `handle_cfind` never checks
  `affected_sop_class`; it only echoes it into the responses
  (src/dimse/scp/cfind.rs:29-58, :71, :88). An accepted MWL context would
  produce a query at the default `STUDY` level answered with study matches —
  wrong data rather than a clean refusal.
* **DIMSE-N** (MPPS N-CREATE, Storage Commitment N-ACTION). These land in
  `AssocMessage::Unknown`, which logs "Unsupported DIMSE command; ignoring" and
  **returns no response** (src/dimse/scp/handler.rs:454-456). The peer blocks
  until its read timeout.

Both are latent defects today — they simply cannot be reached while the
abstract syntax list keeps those associations out. Promiscuous mode makes them
reachable, so they are a prerequisite, not an optional extra.

### Outbound — DICOMWeb → DIMSE C-STORE already works

The outbound C-STORE association derives its abstract syntaxes from the
instances, not from a list: `establish_association_cstore[_tls]` take
`&[(String, String)]` (src/dimse/scu/client.rs:512, :408), and both
`backend::dimse::store` and `store_batch` build those pairs from the instance
data itself (src/backend/dimse.rs:299-302, :223). A private class arriving via
STOW-RS is therefore already proposed to the destination. If the destination
refuses it, the instance fails — the correct outcome, since the gateway cannot
make a receiver support a class it does not implement.

Two genuine gaps remain on the outbound side:

1. **C-GET from an upstream PACS.** Since 2026-09-13 (commit 9cc098c)
   `establish_association_cget[_tls]` propose all 89 `STORAGE_SOP_CLASSES`
   (src/dimse/scu/client.rs:247-281, :371-406); `COMMON_STORAGE_SOP_CLASSES`
   no longer exists. A private class is still not proposed. **Plan 21** owns
   this proposal now (see §4).
2. **Push / C-MOVE fallback.** `negotiate_sop_pairs` prefers the backend's
   `list_sop_classes` (src/push.rs:273-305), which the archive and DICOMweb
   backends both implement — private classes covered. But the DIMSE backend
   returns `Ok(None)` (src/backend.rs:264-277), and the fallback is
   `STORAGE_SOP_CLASSES` plus the *first* instance's class. A private class on
   any later instance then has no context, and `push_dimse_one` drops it with
   "no accepted PC, skipping instance" (src/push.rs:395-440, :433).

---

## Design

### 1. Configuration

Two new keys on `ScpConfig` (src/config.rs:330-371), both defaulting to
today's behaviour:

```toml
[frontend.scp]
ae_title = "DICOM-GATEWAY"
port = 11112

# Additional abstract syntaxes to advertise on top of the built-in set —
# private/vendor storage SOP Class UIDs this gateway should accept.
extra_sop_classes = ["1.2.826.0.1.3680043.2.1234.5.1"]

# Accept *any* abstract syntax the peer proposes, including ones not listed
# above. Services the gateway does not implement are refused at DIMSE level
# with status 0122H instead of at negotiation.
accept_unknown_sop_classes = false
```

and one on `DimseClientConfig` (src/config.rs:527), consumed by plan 21:

```toml
[dimse_client]
# Private/vendor storage SOP Class UIDs to propose on C-GET associations to the
# PACS, on top of the built-in set.
extra_sop_classes = ["1.2.826.0.1.3680043.2.1234.5.1"]
```

Two frontend knobs rather than one, because they carry different risk:

* `extra_sop_classes` is deterministic, reviewable, behaves identically on
  plain TCP and DIMSE-TLS, and is the right answer whenever the site knows its
  private UIDs — which is the common case. It also documents itself into the
  conformance statement.
* `accept_unknown_sop_classes` is the genuinely spontaneous mode for the case
  where the UIDs are not known in advance. It stays opt-in because it trades a
  clean negotiation-time refusal for a DIMSE-time one across every service the
  gateway does not implement.

`ScpConfig` derives `Deserialize` with a hand-written `Default`; both fields
get `#[serde(default)]` and an entry in that impl. `DimseClientConfig` has no
`Default`; the field gets `#[serde(default)]`.

### 2. Inbound negotiation

In `handle_connection` (src/dimse/scp/handler.rs:140-142), after the existing
`STORAGE_SOP_CLASSES` loop:

```rust
for sop in &config.frontend.scp.extra_sop_classes {
    opts = opts.with_abstract_syntax(sop.as_str());
}
opts = opts.promiscuous(config.frontend.scp.accept_unknown_sop_classes);
```

That is the whole functional change for the inbound direction, in every
backend mode including the archive. Note the builder order:
`.promiscuous(false)` is already the dicom-ul default, so setting it
unconditionally is safe and keeps the flag visible at the call site.

The presentation-context log already distinguishes accepted from rejected
contexts at `debug` (src/dimse/scp/handler.rs:238-245). Raise the accepted-but-
unlisted case to `info` — "accepted unlisted abstract syntax {uid}" — so an
operator running promiscuously can see what is actually flowing and later pin
it into `extra_sop_classes`. This is the migration path from mode two back to
mode one, and it is the reason the two knobs coexist rather than compete.

Refused contexts are also counted per peer and class for plan 21's "SOP
Classes" dashboard tab (§8 there), so an operator does not have to search the
log for them.

### 3. DIMSE-level guardrails

Required before promiscuous mode is safe to expose; each is a fix on its own
merits.

**Q/R model validation.** Add `STATUS_SOP_CLASS_NOT_SUPPORTED: u16 = 0x0122`
next to the other status constants (src/dimse/mod.rs:56-70), and a small
predicate next to the model constants:

```rust
pub fn is_supported_qr_model(uid: &str) -> bool {
    matches!(uid,
        STUDY_ROOT_FIND | PATIENT_ROOT_FIND | STUDY_ROOT_GET
      | PATIENT_ROOT_GET | STUDY_ROOT_MOVE | PATIENT_ROOT_MOVE)
}
```

In the `CFind` / `CGet` / `CMove` arms of the receive loop
(src/dimse/scp/handler.rs:294-359), check `cmd.affected_sop_class` before
dispatching and, on a miss, send the corresponding `build_*_rsp_command` with
`STATUS_SOP_CLASS_NOT_SUPPORTED` instead of calling the handler. Each arm
already builds exactly that response on the error path, so this reuses the
existing shape.

This also fixes the MWL case described above: a worklist query gets a defined
refusal rather than a list of studies.

**DIMSE-N and other unknown commands.** `AssocMessage::Unknown` must stop
leaving the peer to time out (src/dimse/scp/handler.rs:454-456). Log the
command field and **A-ABORT** the association. Synthesising N-RSP command sets
for services the gateway does not implement is scope creep with no payoff — an
abort is unambiguous, immediate, and honest about the gateway's capability.

**C-STORE needs no gate.** Any accepted context carrying a C-STORE-RQ is
handled correctly regardless of SOP Class; that is the whole point of the
feature. The backend decides whether it can store it.

### 4. Outbound: C-GET proposal set — moved to plan 21

This section originally merged `[dimse_client] extra_sop_classes` into a
static C-GET list and ruled out asking the PACS first. Plan 21 replaces that
decision: the C-GET association proposes the requester's own storage classes
when there is a DIMSE requester, otherwise the built-in list plus
`[dimse_client] extra_sop_classes` plus classes learned at runtime, capped at
128 contexts by construction, with a recovery pass for instances whose class
was not proposed.

What stays here is only the configuration key (§1), so both plans read the
same setting.

### 5. Outbound: push / C-MOVE fallback

Two changes in src/push.rs:

* `negotiate_sop_pairs` (src/push.rs:273-305): include
  `[dimse_client] extra_sop_classes` in the fallback branch, alongside
  `STORAGE_SOP_CLASSES` and the first instance's own pair. Plan 21 routes the
  resulting list through its capped context builder.
* `push_dimse_one` (src/push.rs:395-440): when no accepted context matches,
  fall back to a **supplementary single-instance association** via the existing
  `backend::dimse::store` path instead of skipping the instance. This closes
  the case structurally — the supplementary association proposes exactly that
  instance's class — and costs one extra connection only for instances the main
  association could not carry.

The second change is what makes the fallback correct rather than merely wider,
and it benefits standard classes too: any instance whose class was missing from
the up-front proposal is currently dropped. The archive and DICOMweb backends
already list their classes exactly, so in practice this matters for the DIMSE
backend.

### 6. What does not change

* **Transfer syntaxes.** The frontend accepts Explicit and Implicit VR LE only
  (src/dimse/scp/handler.rs:136-137). A private class proposed *solely* with a
  compressed transfer syntax still gets `TransferSyntaxesNotSupported`. That is
  an orthogonal limitation, already documented in the DCS
  (doc/dcs/05_2_dimse_services.md:35), and is not addressed here.
* **The C-MOVE sub-SCP**, already promiscuous (src/dimse/scu/cmove.rs:228).
* **The DICOMweb frontend and STOW-RS path** — no negotiation, nothing to fix.
* **The archive's outbound proposals** — already exact (see *Archive mode*).
* **`STORAGE_SOP_CLASSES`** stays as the built-in baseline; `extra_sop_classes`
  adds to it rather than replacing it.

---

## Implementation steps

1. **config** — `extra_sop_classes` and `accept_unknown_sop_classes` on
   `ScpConfig`; `extra_sop_classes` on `DimseClientConfig`; extend the
   `ScpConfig` `Default` impl. (src/config.rs)
2. **status + predicate** — `STATUS_SOP_CLASS_NOT_SUPPORTED`,
   `is_supported_qr_model`. (src/dimse/mod.rs)
3. **inbound negotiation** — extra abstract syntaxes, `promiscuous(…)`,
   unlisted-context `info` log. (src/dimse/scp/handler.rs:125-142, :238-245)
4. **guardrails** — Q/R model check in the three C-verb arms; A-ABORT on
   `Unknown`. (src/dimse/scp/handler.rs:294-359, :454-456)
5. **outbound C-GET** — done by plan 21 (its base list reads
   `[dimse_client] extra_sop_classes`).
6. **outbound push** — fallback list, and the supplementary-association path in
   `push_dimse_one`. (src/push.rs)
7. **config GUI** — the `[frontend.scp]` pane gains the two fields and the
   `[dimse_client]` pane the UID list; a multi-line UID list plus a checkbox.
   (src/bin/config_gui/components.rs and render.rs, mirroring how
   `allowed_callers` is already edited; models.rs and app.rs for the new
   fields)
8. **docs** —
   * `[frontend.scp]` table in doc/manual/03_configuration_reference.md:27-39
     and `[dimse_client]` table at :80-100.
   * `[frontend.scp]` block in config.toml. **Note:** config.toml still opens
     with a top-level `[scp]` table (config.toml:1-10), but `Config` has no
     `scp` field — only `frontend.scp` (src/config.rs:277-305, :107). That
     table is silently ignored today; fix it in the same pass.
   * DCS: doc/dcs/05_2_dimse_services.md:37-45 (SCP of the Storage SOP
     Classes) and doc/dcs/09_iods.md:29 (Supported Storage SOP Classes) must
     state that the accepted set is configurable and may be extended with
     private classes, and that it also limits which classes a C-GET SCU can
     retrieve.

## Tests

The SCP tests already stand up real associations over loopback
(src/dimse/scp/handler.rs, tests from :520), and `backend_tests.rs` /
`push.rs` have working in-process SCP harnesses to copy.

* A private storage UID is **rejected** by default — the presentation context
  comes back `AbstractSyntaxNotSupported` and the association still
  establishes.
* The same UID is **accepted** when listed in `extra_sop_classes`, and a
  C-STORE on that context reaches the backend with the private UID intact.
* The same UID is **accepted** under `accept_unknown_sop_classes = true`
  without being listed.
* **Archive round trip:** with the archive backend and the UID listed, a
  C-STORE of a private instance followed by a C-GET proposing that class
  returns the instance; without the listing the C-GET reports it as a failed
  sub-operation (`0xC000`, failed = 1).
* Under promiscuous mode, a C-FIND on an unsupported model (Modality Worklist)
  returns status `0122H` and **no** pending matches — the regression guard for
  src/dimse/scp/cfind.rs ignoring `affected_sop_class`.
* Under promiscuous mode, an unknown command field aborts the association
  rather than hanging: the peer's next `receive` returns an abort, not a
  timeout.
* Role negotiation: a private class proposed with the SCP role gets that role
  confirmed in the A-ASSOCIATE-AC (extends the existing standard-class test at
  src/dimse/scp/handler.rs:1247).
* Push: a batch whose *second* instance carries a class absent from the
  negotiated set is delivered via a supplementary association instead of being
  counted as failed.

## Decisions taken

* **`accept_unknown_sop_classes` defaults to `false`.** Existing deployments
  see no behaviour change on upgrade. Promiscuous acceptance is a deliberate
  posture — it makes the gateway advertise support it cannot honour for every
  service DICOM defines — and should be chosen, not inherited.
* **Both knobs ship together.** `extra_sop_classes` alone cannot serve a site
  that does not know its vendor UIDs up front, which is the question that
  prompted this plan. Promiscuous alone gives operators no way to narrow the
  policy once they have learned the UIDs. The `info` log in §2 is the bridge
  between the two.
* **Guardrails are in scope, not deferred.** They are what makes promiscuous
  mode a net improvement rather than a regression; shipping the flag without
  them would turn a clean negotiation-time rejection into wrong query results
  and hung peers.
* **Outbound C-GET belongs to plan 21** (decided 2026-09-15). The static-list
  approach of the original §4 kept every retrieve at ~90 contexts and still
  failed for any class nobody configured.

## Rejected alternatives

**Sniff the A-ASSOCIATE-RQ, then build the options.** `TcpStream::peek` does
not consume, so on plain TCP the proposed abstract syntaxes could be parsed
first, the unknown ones added via `with_abstract_syntax`, and `establish()`
left to re-read the same bytes — giving fully *selective* spontaneous
acceptance with no promiscuous flag and no guardrails needed. It dies on TLS:
pre-handshake the peeked bytes are TLS records, not PDUs. A mechanism that
works only on unencrypted connections is not acceptable now that the frontends
support mTLS (plan 13).

**Wrap the socket to replay buffered bytes.** Not possible without a fork:
`establish` and `establish_tls` take a concrete `TcpStream`
(dicom-ul-0.10.0/src/association/server.rs:1009, :1085), not a generic stream.
This project deliberately moved off the `dicom-ul-patched` fork and should not
reintroduce one for this.

**Upstream a per-UID acceptance callback on `Negotiation`.** The right
long-term fix, and worth raising with dicom-ul — it would make
`accept_unknown_sop_classes` unnecessary by letting the gateway accept unknown
*storage* classes while still refusing MWL and DIMSE-N at negotiation time. Out
of scope here; the work in §3 is not wasted either way, since the guardrails
remain correct behaviour regardless of where the acceptance decision is made.
