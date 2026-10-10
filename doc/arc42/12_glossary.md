# 12 — Glossary

## DICOM and FHIR terms

| Term | Definition |
|---|---|
| **AE / AE title (AET)** | Application Entity; a named DICOM endpoint (up to 16 characters) |
| **Association** | A negotiated DICOM connection over TCP, set up with A-ASSOCIATE-RQ/AC/RJ and closed with A-RELEASE or A-ABORT |
| **Bulk data** | Large attribute values (e.g. pixel data) retrieved separately from DICOM JSON metadata via WADO-RS |
| **C-CANCEL** | Request to stop an ongoing C-FIND / C-GET / C-MOVE |
| **C-ECHO** | DICOM verification operation (ping) |
| **C-FIND** | DICOM query operation; returns matching patient / study / series / instance records |
| **C-GET** | DICOM retrieve; the server sends instances back as C-STORE sub-operations on the same association |
| **C-MOVE** | DICOM retrieve; the server pushes instances to a (possibly third-party) AE on a new association |
| **C-STORE** | DICOM store operation; sends one instance to a remote AE |
| **DICOM JSON** | JSON encoding of DICOM datasets (PS3.18 Annex F) |
| **DICOM-TLS** | TLS applied to a DICOM association (PS3.15) |
| **DICOMweb** | REST API for DICOM (PS3.18): QIDO-RS, WADO-RS, STOW-RS, SEND-RS |
| **DIMSE** | DICOM Message Service Element; the classic request/response protocol over TCP |
| **FHIR R4** | HL7 Fast Healthcare Interoperability Resources, release 4 |
| **Frames** | Individual frames of a multi-frame instance, retrievable via WADO-RS |
| **ImagingStudy** | FHIR resource summarising a DICOM study, with an endpoint for retrieval |
| **Move Originator Message ID** | Element (0000,1031) that a PACS copies into C-STORE sub-operations of a C-MOVE; used to route them |
| **mTLS** | Mutual TLS; the client also presents a certificate |
| **PACS** | Picture Archiving and Communication System |
| **Part 10 file** | DICOM file format (PS3.10) with File Meta group; the unit of storage in the archive |
| **PDU** | Protocol Data Unit; the framing layer of the DICOM upper layer |
| **Presentation context** | A negotiated pair of abstract syntax (SOP class) and transfer syntax; at most 128 per association |
| **QIDO-RS** | Query based on ID for DICOM Objects; RESTful search |
| **Rest-hook** | FHIR Subscription channel type: the server POSTs a notification to a subscriber URL |
| **SCU / SCP** | Service Class User (client) / Service Class Provider (server) |
| **SEND-RS** | DICOMweb push service (Supplement 248): ask a server to send instances to a destination |
| **SOP class** | Service-Object Pair class; identifies a DICOM service + object type combination |
| **SOP instance UID** | Globally unique identifier for one DICOM instance |
| **STOW-RS** | Store Over the Web; RESTful DICOM storage |
| **Transfer syntax** | Encoding rules for a DICOM dataset (e.g. Implicit VR Little Endian, JPEG 2000) |
| **User Identity negotiation** | PS3.7 association sub-item carrying a credential; type 5 = JWT |
| **VNA** | Vendor Neutral Archive; a PACS-agnostic long-term image store |
| **WADO-RS** | Web Access to DICOM Objects; RESTful retrieve of instances, metadata, bulk data, frames |

## Project-specific terms

| Term | Definition |
|---|---|
| **Admin UI** | Browser observation and configuration page served by each instance on `[admin] bind_addr` |
| **Archive browser** | Loopback-only search-and-send page over the local archive (`[archive] browser_bind_addr`) |
| **`attach`** | `dicom-gateway attach`: renders the TUI of a running instance via the observe endpoint |
| **Backend** | The outbound side of the gateway: DICOMweb, DIMSE SCU or local archive. Exactly one per instance |
| **BackendTrait** | Rust trait all frontends call: `echo`, `find`, `retrieve`, `store`, `store_batch`, `store_stream`, `list_sop_classes`, `delete` |
| **`collect`** | Pipeline state primitive: values held under a key until nothing was added for a quiet period, then handed to `on_settled` |
| **Changes feed** | Non-standard `GET {mount}/changes?since=` over the archive's monotonic change log |
| **`derived_uid`** | Pipeline helper that makes a deterministic `2.25.` UID from a list of parts, so re-processing yields the same UIDs |
| **`disabled_services`** | Per-interface switch list that turns individual DIMSE / DICOMweb services off |
| **Emit** | A pipeline hook producing a new instance (`ctx.emit`), which the gateway stores through the backend |
| **`execute_push`** | Shared find → retrieve → deliver pipeline behind C-MOVE, SEND-RS and archive-browser sends |
| **FairPool** | Backend connection pool that divides its slots between the operations in flight |
| **Frontend** | The inbound side: DIMSE SCP, DICOMweb HTTP, FHIR |
| **GatewayState** | In-process state: associations, HTTP request log, counters, log ring, transfer rings, perf records, SOP-class counters |
| **Hook** | A pipeline script function the gateway calls: `on_receive`, `on_stored`, `on_association_closed`, `on_settled` |
| **InstanceData** | Internal type carrying the instance bytes (`Bytes`) plus SOP class / instance UID and transfer syntax |
| **InstanceId** | Enum identifying a retrieve scope: Study, Series or Instance |
| **Instance (gateway)** | One running gateway process with its own `.toml`; the file stem is its name |
| **Learned SOP classes** | Storage classes the DIMSE backend discovered its PACS holds; proposed up front afterwards |
| **Local archive** | Built-in backend storing Part-10 files on disk, indexed by SQLite |
| **`mark`** | Pipeline state primitive: a named set of remembered values, each with a lifetime (`is_marked` checks it) |
| **Move listener** | The single C-STORE SCP a DIMSE backend binds for C-MOVE sub-operations |
| **Observe endpoint** | Owner-only unix socket / named pipe carrying `Snapshot`s of a running instance |
| **OpMeter** | Per-request timing collector feeding the Performance tab |
| **PeerLimiter** | Per-source-IP concurrency cap at the frontends |
| **Pipeline** | A Rhai script attached to an extra called AE title of the SCP; C-STOREs to that AE title run through its hooks (ADR-23) |
| **`pipeline-test`** | `dicom-gateway pipeline-test`: runs a configured pipeline's script over files, offline |
| **Pipeline parameters** | Values in `[frontend.scp.pipelines.params]`, checked against the script's `fn parameters()` declaration |
| **Plan NN** | Numbered design document in `src/doc/plan-NN-*.md` |
| **Rhai** | Embedded, sandboxed scripting language written in pure Rust; the language of pipeline scripts |
| **Readahead budget** | Byte limit on instances received but not yet delivered |
| **Reconcile** | Startup two-way sync between the archive index and the files on disk |
| **RET\<port\>** | C-MOVE auto-routing: a MoveDestination of the form `RET11112` routes to the caller's IP on port 11112, without TLS |
| **Retrieve cache** | Short-lived per-token Part-10 cache of DIMSE retrieves, serving WADO-RS metadata → bulk data / frames |
| **Snapshot** | Serializable form of `GatewayState` shared by TUI, attach, tray and admin UI |
| **Tray** | `dicom-gateway-tray`: manages every instance in a deployment folder |
