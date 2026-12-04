# Plan 46 — Archive browser: multi-select

> *Status: **implemented 2026-12-04** (issue #83). Step 1 is unit-tested;
> the page is not yet checked by hand (see Verification). Closes the open item
> "Multi-select (send several unrelated studies at once)" of
> [plan 26](plan-26-archive-browser.md#open). Server changes are small
> (step 1); the work is in the page (steps 2–6).*

## Context

The archive browser (plan 26) sends, deletes and builds a WADO-RS URL for
**one** entry: the node selected in the tree. A patient already stands for
its studies, so one action can cover several studies — but only of one
patient. Sending three studies of three patients is three searches, three
selections and three sends.

The API is already list-based:

- `POST /api/send` and `POST /api/delete` take `items: Vec<ScopeItem>`, at
  most `MAX_ITEMS = 1000` ([send.rs](../archive_browser/send.rs),
  [delete.rs](../archive_browser/delete.rs)).
- Send runs one `execute_push` per entry, so an entry that delivers nothing
  is reported as `not_found` by name. Each entry writes its own transfer
  audit records (plan 43).
- Delete removes entry by entry through `Backend::delete` and writes one
  DICOM Instances Accessed (Delete) record per study (plan 43).

So multi-select is mostly a page change. What it needs is a clear meaning of
"the selection": what it covers when entries overlap, and whether it survives
a new search.

## Decisions

1. **A basket, not a tree selection.** The selection is a map keyed by scope
   (`study`, `study/series`, `study/series/sop`, or `patient:<id>`), each
   entry holding its `ScopeItem`s and a label. It is *not* cleared by a new
   search, since "unrelated studies" usually means several patients and so
   several searches. A search re-renders the tree and ticks the checkboxes
   of entries in the basket. The basket lives in page memory only; a reload
   empties it (no `localStorage`: it holds patient data).
2. **Checkboxes on rows.** Each row gets a checkbox in front of its toggle.
   Space toggles the focused row's checkbox; Enter keeps expanding /
   opening the dump (Space no longer expands). Ctrl-click toggles, Shift-click
   ticks the visible range from the last ticked row. The tree gets
   `aria-multiselectable="true"`, items `aria-checked`. Without checkboxes
   the choice is invisible on a keyboard and clashes with double-click.
3. **Focus stays separate.** The focused node (`selected` today, renamed
   `focused`) still drives the detail pane, the arrow keys and **Create
   URL**. Send and Delete act on the basket; when the basket is empty they
   act on the focused node, as today, so the one-entry workflow is
   unchanged.
4. **An ancestor covers its descendants.** Ticking a patient covers its
   studies; ticking a study covers its series. A covered row shows as ticked
   and disabled; ticking an ancestor removes the covered descendants from
   the basket. The request carries only the topmost entries, with study UIDs
   de-duplicated across patients and studies — otherwise a send delivers
   twice and a delete reports its second entry as already gone.
5. **Delete keeps going.** With many entries, stopping at the first error
   leaves an unknown part deleted. The server deletes every entry and
   reports each failure; the page removes exactly what is gone.
6. **The confirmation lists what goes.** A `<dialog>` replaces
   `window.confirm`: the totals ("2 patients, 5 studies, 1 series — 37
   studies in all, 2.4 GB") and the list of entries, scrollable, with
   Delete as the non-default button.
7. **Delete stays one request.** The job/poll model send uses is not needed
   for tens of studies on loopback. It is listed under *Open* in case large
   deletes turn out slow.
8. **Sends stay one association per entry.** Grouping identifiers into one
   `execute_push` would be faster for many small entries but loses the
   per-entry `not_found`. Not changed.

## Steps

### 1. Server: delete reports failures per entry

`src/archive_browser/delete.rs`:

- On `Err(e)` from `backend.delete`, record the audit outcome as now, push
  `{ "scope": item.describe(), "error": format!("{e:#}") }` to `failed`, log
  it, and **continue**.
- Answer `200` with `{ deleted, not_found, failed }`. Answer `500` only
  when *every* entry failed (nothing was removed), with the same body.
- Return each entry's outcome keyed by its position in `items`
  (`results: [{ "index": i, "outcome": "deleted" | "not_found" | "failed",
  "instances": n }]`) so the page can match them up without parsing
  `describe()` text. `not_found` and `failed` stay for the status line.

Tests (new `#[cfg(test)]` in `delete.rs`; no browser test drives a backend
yet, so the loop moves into a function over a small delete trait that a stub
implements, and `post_delete` calls it): two studies, one already gone → one
`deleted`, one `not_found`; an entry whose delete fails (read-only file, or a
backend stub) between two good ones → both good ones deleted, one `failed`,
status 200.

`send.rs` is unchanged. `MAX_ITEMS` stays 1000 for both.

### 2. Page: basket model

`browser.js`:

- `const basket = new Map()` — key → `{ kind, label, items, patientId? }`.
  `scopeKey(node)` derives the key from UIDs, so a node from a later search
  matches an entry ticked in an earlier one.
- `tick(node, on)` applies decision 4: ticking removes basket entries whose
  key lies under the node's key; a node under a ticked ancestor cannot be
  ticked.
- `runSearch` no longer clears the basket, only the focus.
- `basketItems()` flattens the entries to `ScopeItem`s, de-duplicating by
  study UID (a study item covers series/instance items of that study).
- A patient entry stores its PatientID; its studies are resolved at action
  time (step 5), not at tick time.

### 3. Page: tree rendering and keys

- `renderNode` adds `<input type="checkbox" tabindex="-1">` to the row; its
  state comes from the basket (ticked, covered = ticked + disabled).
  Clicking it ticks without moving the focus' detail pane.
- `updateNode` / `refreshRow` keep the checkbox in step; a stale node's
  checkbox is disabled and its entry dropped from the basket.
- Keys: Space → tick; Enter → expand / dump; Ctrl+A → tick every visible
  row of the focused row's level. Row click with Ctrl / Shift as decision 2.
- CSS: checkbox column in `browser.css`, ticked rows tinted, covered rows
  muted.

### 4. Page: send bar

- `updateSendBar` shows, with a non-empty basket:
  "Send **3 studies, 1 series** (2 patients) to [target] [Send] … ·
  *Show* · *Clear*". *Show* opens a list of basket entries, each removable.
  With an empty basket it reads as today.
- The send line in `#sends` describes the basket the same way.
- **Create URL** is unaffected: it uses the focused node.
- Over `MAX_ITEMS` entries after expansion: Send and Delete are disabled
  with "at most 1000 entries at once — narrow the selection".
- After a send is accepted the basket is kept (the same set is often sent
  to a second target); *Clear* empties it.

### 5. Page: delete

- Resolve each patient entry through `patientStudies` (every study under
  the ID, not only those found), in parallel; merge with the other entries
  and de-duplicate (step 2).
- Open the confirmation dialog (decision 6) with totals and list; sizes from
  the nodes where known, otherwise omitted.
- After the answer: for each `deleted` / `not_found` result, drop its entry
  from the basket and, if its node is in the current tree, `removeNode` it
  (the parent-cleanup rules stay; focus moves once at the end, not per
  node). `failed` entries stay ticked and are listed in the status line.
- `removeNode` gets a `refocus = true` parameter so a batch can remove
  without jumping focus each time.

### 6. Documentation

- Plan 26: strike the open item, link here.
- `doc/manual/` archive browser section (in the operations / patients
  chapter, wherever plan 26 put it): ticking, the basket across searches,
  Space vs Enter, the delete dialog.
- STRIDE §8 *Archive browser*: one line — multi-select raises the reach of
  one mistaken delete or send; mitigations: `allow_delete`, the totals in
  the confirmation, per-study audit records. The exposure assessment does
  not change.
- `CHANGELOG` / release notes if the project keeps one for UI changes.

## Verification

- Unit tests of step 1.
- Live on a scratch instance with the test data:
  - tick two studies of two patients from two searches, send to a local
    store SCP → both arrive, one send line, counts add up;
  - tick a patient and one of its studies → the study row is covered, the
    request carries the patient's studies once;
  - delete a basket of a study, a series of another study and an instance
    of a third → tree updated, basket empty, three Delete audit records in
    the Audit page;
  - delete with one entry removed meanwhile (DICOMweb DELETE in another
    tab) → reported as already gone, the rest deleted;
  - keyboard only: search, arrows, Space, Send, Delete dialog.
- Screen reader smoke test (NVDA): the tree announces "checked" /
  "not checked".

## Open

- A delete job with polling, if large deletes prove slow in one request.
- Grouping send entries into one association per target when the basket
  holds many single instances.
- Restricting targets / a login (plan 26, *Before this leaves loopback*) is
  unchanged by this plan and still required before exposure.
