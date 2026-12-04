# Plan 26 — Archive browser

> *Status: implemented 2026-09-24, uncommitted. Verified on a scratch
> instance: QIDO search/paging over HTTP, send by C-STORE (dcmtk storescp) and
> STOW-RS (a second gateway). Tree interaction in the page was checked by hand.*

## Scope

With the local archive backend, the gateway can serve an **archive browser**:
a page on its **own port**, separate from the admin UI, that

- searches the archive by one term matched against **Patient Name and
  Patient ID**;
- shows the result as a tree **Patient → Study → Series → Instance**, where
  study and series nodes show `[+]` at once and query their children when
  first expanded;
- shows, folded away behind a "Query details" menu button, the QIDO-RS request
  and returned attributes of every level on the path to the selected node;
- **sends** the selected patient, study, series or instance to a typed target:
  `AET@host:port` by C-STORE, or an `http(s)://…` DICOMweb service root by
  STOW-RS. Targets used before are offered in a drop-down.

It is a **test feature**: no login, no TLS.

## Decisions

| Decision | Choice |
|---|---|
| Where | Own listener, `[archive] browser_bind_addr` (default `127.0.0.1:8090`); not a tab of the admin UI |
| Switch | `[archive] browser = false`; editable in the admin config editor (Archive section) and the desktop editor |
| Authentication | None for now. Loopback by default; while bound to loopback, only requests whose `Host` is a loopback name are answered (DNS-rebinding guard) |
| How the page queries | QIDO-RS served by this listener (`/dicomweb/studies/…`), through the frontend's own QIDO code over the same archive store |
| Send targets | Free text, parsed server-side; history kept in the viewer's browser (`localStorage`) |
| Send pipeline | `push::execute_push`, as C-MOVE and SEND-RS use: C-STORE (`PushDelivery::DimseCStore`) or STOW-RS (`PushDelivery::StowRs`) |

Why not the DICOMweb frontend: a different origin (CORS on the
internet-facing router), the archive enforces JWTs there, and a DIMSE-only
archive instance has no DICOMweb frontend at all.

## As built

| Piece | Where |
|---|---|
| Config: `browser`, `browser_bind_addr`, `Config::archive_browser()`, address validation, port-clash check | `src/config.rs` |
| Editor fields | `src/config_edit/draft.rs`, `src/admin/form.rs`, `src/bin/config_gui/components.rs` |
| QIDO core shared (`run_cfind` takes a `&Backend`), `limit`/`offset` + PS3.18 `Warning: 299` when cut | `src/dicomweb/server/qido/{handlers,params}.rs` |
| Listener, host guard, QIDO routes (result cap 2000), SOP class names | `src/archive_browser/mod.rs` |
| Send: target parsing, jobs, `POST /api/send`, `GET /api/send/{id}` | `src/archive_browser/send.rs` |
| Delete on every level | `src/archive_browser/delete.rs` |
| Instance content (tag, name, VR, VM, value) | `src/archive_browser/dump.rs` |
| Page | `src/archive_browser/assets/{index.html,browser.js,browser.css}` |

`limit`/`offset` are applied to the result list after the backend query, for
every backend, so the frontend's QIDO-RS gained them too.

Browser queries use a meter nothing records, so they do not appear in the
admin Performance tab. Sends appear there as outgoing transfers.

### Search

Two QIDO-RS requests in parallel — `PatientName=*term*` and
`PatientID=*term*` (a term that already holds `*` or `?` is sent as typed) —
merged on StudyInstanceUID. Patients are grouped by PatientID, or by name
where there is none; one ID under several names is one patient with an
"N names" badge.

The archive matches wildcards with SQLite `LIKE`, which is case-insensitive
for ASCII only: `müller` does not find `MÜLLER`.

### Empty study or series

The archive stores no study or series records: `find_studies` / `find_series`
aggregate the `instances` table, so an empty study or series cannot exist. An
expansion that returns nothing means the node was removed after the search
(DELETE extension, or reconcile dropping rows whose files are gone). The node
is marked "no longer in the archive", struck through and not expandable, and
the status line offers to search again. A send reports such scopes as
`not_found`.

### Send

- `AET@host:port` → C-STORE, calling AE = `[frontend.scp] ae_title`, no TLS,
  `[frontend.scp] cmove_associations` parallel associations.
- `http(s)://…` → STOW-RS to `{url}/studies`; a trailing `/studies` is
  stripped. OS trust store for HTTPS, no token.
- One `execute_push` per selected scope (a patient is its studies), so a scope
  that delivers nothing is known to be gone.
- `POST /api/send` needs a JSON body, so a cross-origin page cannot send it
  without a CORS preflight, which this listener never answers. A foreign
  `Origin` is refused as well.

### Delete

A "Delete…" button beside Send removes the selected patient, study, series or
instance after a confirmation. `POST /api/delete`
(`src/archive_browser/delete.rs`) calls `Backend::delete`, the same removal as
the non-standard DICOMweb DELETE, so the change feed records it the same way.
It is governed by the same `[archive] allow_delete`: when that is off, the
button is not shown and the endpoint answers 405.

A patient is **every study stored under its Patient ID**: the page re-queries
`PatientID=<id>` (exact) before confirming, so studies the name search did not
show, or stored under a differently spelled name, go too; the confirmation
states the count. A patient without an ID is the studies shown. After a
delete the node leaves the tree, and so does a parent left without children.

### Create URL

"Create URL", between Send and Delete, is active on a study, series or
instance and opens a dialog with its WADO-RS URL on this gateway's DICOMweb
frontend (`{scheme}://{host}:{port}{path}/studies/…`) and a Copy button. The
page learns the endpoint from a `<meta>` the server fills
(`archive_browser::wado_link`): scheme from the frontend's TLS, port and mount
path from `[frontend.dicomweb]`; a frontend bound to every interface is named
by the host the page was opened with. The button stays disabled on a
DIMSE-only instance or with WADO switched off, and the dialog notes when
`[auth]` makes the URL need a bearer token.

### Instance content

Double-clicking an instance (or Enter on it) opens a dialog listing every attribute as tag, name, VR, VM, value — the File Meta
group first, sequence items nested below their sequence, with a filter field.
`GET /api/instances/{sop}/dump` (`src/archive_browser/dump.rs`) reads the
stored file and names the tags from the standard dictionary. Binary values
show their size and first 16 bytes; text is cut at 512 characters; at most
20 000 rows. A Part-10 file over 64 MB is read only up to its pixel data.

## Before this leaves loopback

The free-text target lets anyone who can open the page make the gateway send
patient data to any address it can reach — the same problem as the open
SEND-RS destination SSRF. Before binding the browser to a network address:

1. a login (the admin UI's session/CSRF code can be reused), and
2. either restricting targets to `[[move_destinations]]` or an SSRF check on
   typed ones.

## Open

- STOW-RS targets that need a bearer token or client certificate.
- DIMSE targets that need TLS.
- ~~Multi-select (send several unrelated studies at once).~~ Done in
  [plan 46](plan-46-archive-browser-multi-select.md).
